//! Portable playlist import without credentials for third-party services.

use crate::{AuthenticatedError, Client, Error, MusicLink, Track, library::PlaylistSummary};
use std::collections::{HashMap, HashSet};

/// An entry's locator is never fetched or sent as a search term.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImportedPlaylistEntry {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub locator: String,
    pub duration_seconds: Option<u32>,
}

/// Playlist metadata and entries parsed from an M3U or extended M3U document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImportedPlaylist {
    pub title: Option<String>,
    pub entries: Vec<ImportedPlaylistEntry>,
}

/// One outcome per source entry, in input order. Only the first occurrence
/// of each resolved video is submitted to the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaylistMatch {
    Matched(String),
    Duplicate(String),
    Missing,
    Ambiguous,
}

#[derive(Debug)]
#[non_exhaustive]
pub struct PlaylistImportReport {
    /// Absent when no tracks matched.
    pub playlist: Option<PlaylistSummary>,
    pub matches: Vec<PlaylistMatch>,
    /// Number of tracks in confirmed batches, excluding duplicates.
    pub added: usize,
    /// First unconfirmed batch. Check the destination before retrying.
    pub failure: Option<AuthenticatedError>,
}

impl ImportedPlaylist {
    /// Resolves direct links locally and searches the first songs page for
    /// each distinct metadata query. This method does not edit the account.
    pub async fn resolve(&self, client: &Client) -> Result<Vec<PlaylistMatch>, Error> {
        let mut results = Vec::with_capacity(self.entries.len());
        let mut seen = HashSet::new();
        let mut cache = HashMap::new();
        for entry in &self.entries {
            let mut result =
                if let Ok(MusicLink::Track { video_id, .. }) = MusicLink::parse(&entry.locator) {
                    PlaylistMatch::Matched(video_id)
                } else if let Some(title) = entry.title.as_deref().and_then(nonempty) {
                    let artist = entry.artist.as_deref().unwrap_or_default();
                    let key = (
                        normalized(&title),
                        normalized(artist),
                        entry.duration_seconds,
                    );
                    if let Some(previous) = cache.get(&key) {
                        PlaylistMatch::clone(previous)
                    } else {
                        let query = format!("{title} {artist}");
                        let page = client.search_songs(query.trim()).await?;
                        let choice = entry.select(&page.tracks);
                        cache.insert(key, choice.clone());
                        choice
                    }
                } else {
                    PlaylistMatch::Missing
                };
            if let PlaylistMatch::Matched(id) = &result
                && !seen.insert(id.clone())
            {
                result = PlaylistMatch::Duplicate(id.clone());
            }
            results.push(result);
        }
        Ok(results)
    }
}

fn normalized(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl ImportedPlaylistEntry {
    fn select(&self, tracks: &[Track]) -> PlaylistMatch {
        let title = normalized(self.title.as_deref().unwrap_or_default());
        let artist = self.artist.as_deref().map(normalized);
        let mut candidates = tracks.iter().filter(|track| {
            crate::is_youtube_video_id(&track.video_id)
                && normalized(&track.title) == title
                && artist
                    .as_ref()
                    .is_none_or(|a| track.artists.iter().any(|name| normalized(name) == *a))
                && self
                    .duration_seconds
                    .filter(|d| *d > 0)
                    .zip(track.duration_seconds)
                    .is_none_or(|(a, b)| a.abs_diff(b) <= 3)
        });
        let Some(first) = candidates.next() else {
            return PlaylistMatch::Missing;
        };
        if candidates.any(|other| other.video_id != first.video_id) {
            PlaylistMatch::Ambiguous
        } else {
            PlaylistMatch::Matched(first.video_id.clone())
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaylistImportError {
    #[error("el documento de playlist supera el límite de 8 MiB")]
    TooLarge,
    #[error("la playlist no es UTF-8 válido")]
    InvalidEncoding,
    #[error("el formato de playlist no es compatible")]
    UnsupportedFormat,
}

/// Parses M3U and extended M3U, preserving URLs or local paths as locators.
pub fn parse_m3u(input: &[u8]) -> Result<ImportedPlaylist, PlaylistImportError> {
    if input.len() > 8 * 1024 * 1024 {
        return Err(PlaylistImportError::TooLarge);
    }
    let text = std::str::from_utf8(input).map_err(|_| PlaylistImportError::InvalidEncoding)?;
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let mut playlist = ImportedPlaylist {
        title: None,
        entries: Vec::new(),
    };
    let mut pending: Option<(Option<String>, Option<String>, Option<u32>)> = None;
    let mut recognized = false;
    for line in lines.by_ref() {
        if line.starts_with('\u{feff}') {
            let line = line.trim_start_matches('\u{feff}').trim();
            if line.is_empty() {
                continue;
            }
            if line == "#EXTM3U" {
                recognized = true;
                continue;
            }
            parse_line(line, &mut playlist, &mut pending, &mut recognized);
            continue;
        }
        parse_line(line, &mut playlist, &mut pending, &mut recognized);
    }
    if !recognized {
        return Err(PlaylistImportError::UnsupportedFormat);
    }
    Ok(playlist)
}

fn parse_line(
    line: &str,
    playlist: &mut ImportedPlaylist,
    pending: &mut Option<(Option<String>, Option<String>, Option<u32>)>,
    recognized: &mut bool,
) {
    if line == "#EXTM3U" {
        *recognized = true;
        return;
    }
    if let Some(value) = line.strip_prefix("#PLAYLIST:") {
        playlist.title = nonempty(value);
        *recognized = true;
        return;
    }
    if let Some(value) = line.strip_prefix("#EXTINF:") {
        let (duration, text) = value.split_once(',').unwrap_or(("", value));
        let duration = duration
            .parse::<i64>()
            .ok()
            .filter(|d| *d >= 0)
            .and_then(|d| u32::try_from(d).ok());
        let (artist, title) = text
            .rsplit_once(" - ")
            .map_or((None, nonempty(text)), |(a, t)| (nonempty(a), nonempty(t)));
        *pending = Some((title, artist, duration));
        *recognized = true;
        return;
    }
    if line.starts_with('#') {
        return;
    }
    if line.contains(['/', '\\']) || std::path::Path::new(line).extension().is_some() {
        *recognized = true;
    }
    let (title, artist, duration_seconds) = pending.take().unwrap_or((None, None, None));
    playlist.entries.push(ImportedPlaylistEntry {
        title,
        artist,
        locator: line.to_owned(),
        duration_seconds,
    });
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_m3u_accepts_direct_links_without_header() {
        let list = parse_m3u(b"https://music.youtube.com/watch?v=demoTrack01\n").unwrap();
        assert_eq!(list.entries.len(), 1);
    }

    #[test]
    fn ambiguous_titles_require_artist_and_duration_to_disambiguate() {
        let make = |id: &str, duration| crate::Track {
            video_id: id.into(),
            title: "Song".into(),
            artists: vec!["Artist".into()],
            duration_seconds: Some(duration),
            album_title: None,
            thumbnails: vec![],
            suggestion_details: None,
        };
        let tracks = [make("demoTrack01", 100), make("demoTrack02", 180)];
        let mut list = parse_m3u(b"#EXTM3U\n#EXTINF:-1,ARTIST - song\nx").unwrap();
        let entry = &mut list.entries[0];
        assert_eq!(entry.select(&tracks), PlaylistMatch::Ambiguous);
        entry.duration_seconds = Some(181);
        assert_eq!(
            entry.select(&tracks),
            PlaylistMatch::Matched("demoTrack02".into())
        );
        entry.artist = Some("Other".into());
        assert_eq!(entry.select(&tracks), PlaylistMatch::Missing);
    }

    #[test]
    fn parses_extended_m3u_metadata_and_plain_entries() {
        let parsed = parse_m3u(b"\xef\xbb\xbf#EXTM3U\n#PLAYLIST:Viaje\n#EXTINF:185,Artista - Cancion\nhttps://example.com/a.mp3\n/local/b.mp3\n").unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Viaje"));
        assert_eq!(parsed.entries[0].title.as_deref(), Some("Cancion"));
        assert_eq!(parsed.entries[0].artist.as_deref(), Some("Artista"));
        assert_eq!(parsed.entries[0].duration_seconds, Some(185));
        assert_eq!(parsed.entries[1].locator, "/local/b.mp3");
    }

    #[test]
    fn rejects_unsupported_and_invalid_documents() {
        assert_eq!(
            parse_m3u(b"random text"),
            Err(PlaylistImportError::UnsupportedFormat)
        );
        assert_eq!(
            parse_m3u(&[0xff]),
            Err(PlaylistImportError::InvalidEncoding)
        );
        assert_eq!(
            parse_m3u(&vec![b'x'; 8 * 1024 * 1024 + 1]),
            Err(PlaylistImportError::TooLarge)
        );
    }
}
