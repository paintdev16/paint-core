use reqwest::Url;

use crate::{
    MUSIC_ORIGIN, is_album_browse_id, is_catalog_browse_id, is_youtube_video_id, public_playlist_id,
};

/// Public YouTube Music targets that can be shared as canonical HTTPS URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MusicLink {
    Track {
        video_id: String,
        start_seconds: Option<u32>,
    },
    Playlist {
        playlist_id: String,
    },
    Album {
        browse_id: String,
    },
    Artist {
        browse_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MusicLinkError {
    #[error("el enlace de YouTube Music no es válido o no se admite")]
    InvalidLink,
    #[error("el identificador del contenido no es válido")]
    InvalidId,
    #[error("la marca de tiempo no es válida")]
    InvalidTimestamp,
}

impl MusicLink {
    /// Parses a direct YouTube Music URL without making a network request.
    pub fn parse(input: &str) -> Result<Self, MusicLinkError> {
        use MusicLinkError::{InvalidId, InvalidLink, InvalidTimestamp};

        let url = Url::parse(input.trim()).map_err(|_| InvalidLink)?;
        if url.scheme() != "https"
            || url.host_str() != Some("music.youtube.com")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(InvalidLink);
        }
        let path = url.path();
        match path {
            "/watch" => {
                let video_id = unique_parameter(&url, "v")?
                    .filter(|id| is_youtube_video_id(id))
                    .ok_or(InvalidId)?;
                let start_seconds = unique_parameter(&url, "t")?
                    .map(|time| {
                        let seconds = time.strip_suffix('s').unwrap_or(&time);
                        if !seconds.bytes().all(|byte| byte.is_ascii_digit()) {
                            return Err(InvalidTimestamp);
                        }
                        seconds.parse().map_err(|_| InvalidTimestamp)
                    })
                    .transpose()?;
                Ok(Self::Track {
                    video_id,
                    start_seconds,
                })
            }
            "/playlist" => {
                let playlist_id = unique_parameter(&url, "list")?;
                let id = playlist_id
                    .as_deref()
                    .and_then(public_playlist_id)
                    .ok_or(InvalidId)?;
                Ok(Self::Playlist {
                    playlist_id: id.to_owned(),
                })
            }
            _ => {
                let (kind, id) = path
                    .trim_start_matches('/')
                    .split_once('/')
                    .ok_or(InvalidLink)?;
                match kind {
                    "browse" if is_album_browse_id(id) => Ok(Self::Album {
                        browse_id: id.to_owned(),
                    }),
                    "browse" | "channel" if is_catalog_browse_id(id) && id.starts_with("UC") => {
                        Ok(Self::Artist {
                            browse_id: id.to_owned(),
                        })
                    }
                    _ => Err(InvalidLink),
                }
            }
        }
    }

    /// Generates a shareable URL after validating the target identifier.
    pub fn to_url(&self) -> Result<String, MusicLinkError> {
        match self {
            Self::Track {
                video_id,
                start_seconds,
            } if is_youtube_video_id(video_id) => {
                let mut url = format!("{MUSIC_ORIGIN}/watch?v={video_id}");
                if let Some(seconds) = start_seconds {
                    use std::fmt::Write as _;
                    write!(url, "&t={seconds}").expect("writing to a string is infallible");
                }
                Ok(url)
            }
            Self::Playlist { playlist_id } => {
                let id = public_playlist_id(playlist_id).ok_or(MusicLinkError::InvalidId)?;
                Ok(format!("{MUSIC_ORIGIN}/playlist?list={id}"))
            }
            Self::Album { browse_id } if is_album_browse_id(browse_id) => {
                Ok(format!("{MUSIC_ORIGIN}/browse/{browse_id}"))
            }
            Self::Artist { browse_id }
                if is_catalog_browse_id(browse_id) && browse_id.starts_with("UC") =>
            {
                Ok(format!("{MUSIC_ORIGIN}/channel/{browse_id}"))
            }
            _ => Err(MusicLinkError::InvalidId),
        }
    }
}

fn unique_parameter(url: &Url, name: &str) -> Result<Option<String>, MusicLinkError> {
    let mut matches = url.query_pairs().filter(|(key, _)| key == name);
    let value = matches.next().map(|(_, value)| value.into_owned());
    if matches.next().is_some() {
        return Err(MusicLinkError::InvalidLink);
    }
    Ok(value)
}
