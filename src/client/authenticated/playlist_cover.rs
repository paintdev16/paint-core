use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, ORIGIN, REFERER};
use reqwest::{RequestBuilder, Url};
use serde_json::{Value, json};

use super::playlist_history::require_confirmed_edit;
use super::{AuthenticatedClient, AuthenticatedError, UnauthorizedPolicy};
use crate::client::MUSIC_CLIENT_ID;
use crate::{Error, MUSIC_ORIGIN, public_playlist_id};

#[cfg(test)]
mod tests;

const UPLOAD_PATH: &str = "/playlist_image_upload/playlist_custom_thumbnail";
const EDIT_PATH: &str = "/youtubei/v1/browse/edit_playlist";
const MAX_COVER_BYTES: usize = 5 * 1024 * 1024;

impl AuthenticatedClient {
    /// Uploads JPEG bytes and sets them as an owned playlist's custom cover.
    ///
    /// The SDK checks the JPEG signature and accepts at most 5 MiB. YouTube Music
    /// validates the actual image and applies the cover after successful upload.
    pub async fn set_playlist_cover(
        &self,
        playlist_id: &str,
        jpeg: &[u8],
    ) -> Result<(), AuthenticatedError> {
        let playlist_id = public_playlist_id(playlist_id).ok_or(Error::InvalidPlaylistId)?;
        if jpeg.len() > MAX_COVER_BYTES {
            return Err(Error::InvalidConfig("la portada supera el límite de 5 MiB").into());
        }
        if jpeg.len() <= 5
            || !jpeg.starts_with(&[0xff, 0xd8, 0xff])
            || !jpeg.ends_with(&[0xff, 0xd9])
        {
            return Err(Error::InvalidConfig("indica una imagen JPEG para la portada").into());
        }

        let policy = UnauthorizedPolicy::ExpireSession;
        let mut origin_endpoint = self.client.base_url.clone();
        origin_endpoint.set_path(UPLOAD_PATH);
        let start = self
            .playlist_cover_upload_request(origin_endpoint.clone(), playlist_id, jpeg.len())
            .header("X-Goog-Upload-Command", "start")
            .header(CONTENT_LENGTH, 0)
            .body("");
        let (_, headers) = self.send_authenticated_request(start, policy).await?;
        let upload_url = headers
            .get("X-Goog-Upload-URL")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Url::parse(value).ok())
            .filter(|url| {
                url.origin() == origin_endpoint.origin()
                    && url.path() == UPLOAD_PATH
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
            })
            .ok_or(AuthenticatedError::PlaylistMutationRejected)?;

        let finalize = self
            .playlist_cover_upload_request(upload_url, playlist_id, jpeg.len())
            .header("X-Goog-Upload-Command", "upload, finalize")
            .header("X-Goog-Upload-Offset", "0")
            .body(jpeg.to_vec());
        let (body, _) = self.send_authenticated_request(finalize, policy).await?;
        let uploaded = self.authenticated_json(&body, policy)?;
        let blob_id = uploaded["encryptedBlobId"]
            .as_str()
            .filter(|value| {
                !value.is_empty()
                    && !value
                        .chars()
                        .any(|ch| ch.is_whitespace() || ch.is_control())
            })
            .ok_or(AuthenticatedError::PlaylistMutationRejected)?;

        let confirmed = self
            .post(
                EDIT_PATH,
                json!({"playlistId": playlist_id, "actions": [{
                    "action": "ACTION_SET_CUSTOM_THUMBNAIL",
                    "addedCustomThumbnail": {
                        "imageKey": thumbnail_key(),
                        "playlistScottyEncryptedBlobId": blob_id,
                    },
                }]}),
            )
            .await?;
        require_confirmed_edit(&confirmed)
    }

    /// Removes the custom cover from an owned playlist.
    pub async fn remove_playlist_cover(&self, playlist_id: &str) -> Result<(), AuthenticatedError> {
        let playlist_id = public_playlist_id(playlist_id).ok_or(Error::InvalidPlaylistId)?;
        let confirmed = self
            .post(
                EDIT_PATH,
                json!({"playlistId": playlist_id, "actions": [{
                    "action": "ACTION_REMOVE_CUSTOM_THUMBNAIL",
                    "deletedCustomThumbnail": {"imageKey": thumbnail_key()},
                }]}),
            )
            .await?;
        require_confirmed_edit(&confirmed)
    }

    fn playlist_cover_upload_request(
        &self,
        url: Url,
        playlist_id: &str,
        length: usize,
    ) -> RequestBuilder {
        let mut request = self
            .client
            .http
            .post(url)
            .header(ORIGIN, MUSIC_ORIGIN)
            .header(
                REFERER,
                format!("{MUSIC_ORIGIN}/playlist?list={playlist_id}"),
            )
            .header("X-YouTube-Client-Name", MUSIC_CLIENT_ID)
            .header(
                "X-YouTube-Client-Version",
                &self.client.context.client_version,
            )
            .header(
                CONTENT_TYPE,
                "application/x-www-form-urlencoded;charset=utf-8",
            )
            .header("X-Goog-Upload-Protocol", "resumable")
            .header("X-Goog-Upload-Header-Content-Length", length.to_string());
        if let Some(visitor) = &self.client.context.visitor_data {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        request
    }
}

fn thumbnail_key() -> Value {
    json!({
        "type": "PLAYLIST_IMAGE_TYPE_CUSTOM_THUMBNAIL",
        "name": "studio_square_thumbnail",
    })
}
