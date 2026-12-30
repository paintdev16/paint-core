use std::fs;
use std::path::Path;

use reqwest::Url;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, ORIGIN, REFERER};
use serde_json::json;

use super::{AuthenticatedClient, AuthenticatedError, UnauthorizedPolicy};
use crate::Error;
use crate::client::{MUSIC_CLIENT_ID, MUSIC_ORIGIN};

#[cfg(test)]
mod tests;

const MAX_UPLOAD_BYTES: u64 = 300 * 1024 * 1024;
const UPLOAD_PATH: &str = "/upload/usermusic/http";
const DELETE_PATH: &str = "/youtubei/v1/music/delete_privately_owned_entity";
const SUPPORTED_EXTENSIONS: &[&str] = &["mp3", "m4a", "wma", "flac", "ogg"];

impl AuthenticatedClient {
    /// Uploads a local audio file to the account's private YouTube Music library.
    ///
    /// Browser-cookie authentication is required by the service's upload endpoint.
    /// Files must be smaller than 300 MiB and use MP3, M4A, WMA, FLAC, or OGG.
    pub async fn upload_personal_song(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<(), AuthenticatedError> {
        self.session.validate()?;
        let path = path.as_ref();
        let metadata = fs::metadata(path).map_err(|error| {
            Error::InvalidConfig(if error.kind() == std::io::ErrorKind::NotFound {
                "no existe el archivo de música"
            } else {
                "no se pudo leer el archivo de música"
            })
        })?;
        if !metadata.is_file() || metadata.len() >= MAX_UPLOAD_BYTES {
            return Err(Error::InvalidConfig("el archivo no es válido o supera 300 MiB").into());
        }
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .ok_or(Error::InvalidConfig(
                "el archivo no tiene una extensión compatible",
            ))?;
        if !SUPPORTED_EXTENSIONS.contains(&extension.as_str()) {
            return Err(Error::InvalidConfig("formato de música no compatible").into());
        }
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(Error::InvalidConfig("el nombre del archivo no es válido"))?;
        let bytes = fs::read(path).map_err(|_| Error::Transport)?;
        if bytes.len() as u64 != metadata.len() {
            return Err(Error::Transport.into());
        }

        let mut start_url = if self.client.base_url.host_str() == Some("music.youtube.com") {
            Url::parse("https://upload.youtube.com/").map_err(|_| Error::Compatibility)?
        } else {
            self.client.base_url.clone()
        };
        start_url.set_path(UPLOAD_PATH);
        let auth_user = self
            .session_index
            .to_str()
            .map_err(|_| Error::Compatibility)?;
        start_url
            .query_pairs_mut()
            .append_pair("authuser", auth_user);
        let form = format!("filename={}", encode_form_value(filename));
        let request = self
            .client
            .http
            .post(start_url.clone())
            .header(ORIGIN, MUSIC_ORIGIN)
            .header(REFERER, format!("{MUSIC_ORIGIN}/"))
            .header("X-YouTube-Client-Name", MUSIC_CLIENT_ID)
            .header(
                "X-YouTube-Client-Version",
                &self.client.context.client_version,
            )
            .header("X-Goog-Upload-Protocol", "resumable")
            .header("X-Goog-Upload-Command", "start")
            .header(
                "X-Goog-Upload-Header-Content-Length",
                metadata.len().to_string(),
            )
            .header(
                CONTENT_TYPE,
                "application/x-www-form-urlencoded;charset=utf-8",
            )
            .header(CONTENT_LENGTH, form.len().to_string())
            .body(form);
        let (_, headers) = self
            .send_authenticated_request(request, UnauthorizedPolicy::ExpireSession)
            .await?;
        let upload_url = headers
            .get("X-Goog-Upload-URL")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Url::parse(value).ok())
            .filter(|url| {
                url.scheme() == start_url.scheme()
                    && url.origin() == start_url.origin()
                    && url.path() == UPLOAD_PATH
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
            })
            .ok_or(AuthenticatedError::UploadRejected)?;
        let request = self
            .client
            .http
            .post(upload_url)
            .header(ORIGIN, MUSIC_ORIGIN)
            .header(REFERER, format!("{MUSIC_ORIGIN}/"))
            .header("X-YouTube-Client-Name", MUSIC_CLIENT_ID)
            .header(
                "X-YouTube-Client-Version",
                &self.client.context.client_version,
            )
            .header("X-Goog-Upload-Protocol", "resumable")
            .header("X-Goog-Upload-Command", "upload, finalize")
            .header("X-Goog-Upload-Offset", "0")
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(CONTENT_LENGTH, bytes.len().to_string())
            .body(bytes);
        self.send_authenticated_request(request, UnauthorizedPolicy::ExpireSession)
            .await?;
        Ok(())
    }

    /// Deletes one entity from the account's uploaded music library.
    pub async fn delete_uploaded_entity(&self, entity_id: &str) -> Result<(), AuthenticatedError> {
        if entity_id.is_empty()
            || entity_id.len() > 256
            || !entity_id.starts_with("t_po_")
            || !entity_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(Error::InvalidConfig("indica un ID válido de música subida").into());
        }
        let response = self
            .post(DELETE_PATH, json!({"entityId": entity_id}))
            .await?;
        if response.get("error").is_some_and(|error| !error.is_null()) {
            return Err(AuthenticatedError::UploadRejected);
        }
        Ok(())
    }
}

fn encode_form_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                encoded.push(char::from(byte));
            }
            b' ' => encoded.push('+'),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}
