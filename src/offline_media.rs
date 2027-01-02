use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

mod tags;
#[cfg(feature = "local-playback")]
mod transcode;

const INDEX_FILE: &str = "index.json";
const INDEX_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Folder organization mode for offline downloads (mirrors `aeri`'s `per_list`/`per_artist`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderLayout {
    #[default]
    Flat,
    ByList,
    ByArtistAndList,
}

/// Computes a safe relative folder path for a downloaded list or album.
pub fn resolve_list_folder(
    layout: FolderLayout,
    list_title: &str,
    artist: Option<&str>,
) -> Option<PathBuf> {
    match layout {
        FolderLayout::Flat => None,
        FolderLayout::ByList => Some(PathBuf::from(sanitize_filename(list_title))),
        FolderLayout::ByArtistAndList => {
            let list = sanitize_filename(list_title);
            if let Some(artist) = artist.map(str::trim).filter(|a| !a.is_empty()) {
                Some(PathBuf::from(sanitize_filename(artist)).join(list))
            } else {
                Some(PathBuf::from(list))
            }
        }
    }
}

/// Metadata for one downloaded audio item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OfflineMediaItem {
    pub media_id: String,
    pub file_name: String,
    pub bytes: u64,
    pub content_type: Option<String>,
    /// Whether the item is managed by `synchronize_smart_downloads`.
    #[serde(default)]
    pub automatic: bool,
    /// Absent on legacy entries, which only record their length.
    #[serde(default)]
    pub sha256: Option<[u8; 32]>,
    /// Music video ID this audio-only song download stands in for (`aeri`'s `stands_for`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stands_for: Option<String>,
    /// Additional music video IDs mapped to this downloaded song version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub videos: Vec<String>,
    /// Playlists/collections keeping an automatic download on disk (`aeri`'s `kept_for`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_for: Vec<String>,
    /// Optional relative list/artist folder assigned via [`resolve_list_folder`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_folder: Option<String>,
}

/// A candidate supplied by the app when refreshing automatic downloads.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OfflineDownloadCandidate {
    pub media_id: String,
    pub url: String,
}

impl OfflineDownloadCandidate {
    pub fn new(media_id: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            media_id: media_id.into(),
            url: url.into(),
        }
    }
}

/// Persistent media storage with a total disk budget and bounded downloads.
pub struct OfflineMediaStore {
    root: PathBuf,
    max_bytes: u64,
    http: reqwest::Client,
    writing: Mutex<HashSet<String>>,
    items: Mutex<BTreeMap<String, OfflineMediaItem>>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OfflineMediaError {
    #[error("el medio no está descargado")]
    NotFound,
    #[error("la descarga está dañada o incompleta")]
    Corrupt,
    #[error("el ID de medios no es válido")]
    InvalidId,
    #[error("la URL de medios no es HTTP(S) válida")]
    InvalidUrl,
    #[error("la descarga supera el espacio disponible")]
    LimitExceeded,
    #[error("el servidor devolvió HTTP {0}")]
    HttpStatus(u16),
    #[error("falló la descarga de medios")]
    Transport,
    #[error("falló la conexión durante la descarga: {0}")]
    TransportDetail(String),
    #[error("se agotó el tiempo de espera durante la descarga: {0}")]
    Timeout(String),
    #[error("se requiere autorización para descargar esta fuente: {0}")]
    AuthRequired(String),
    #[error("la fuente de audio no está disponible: {0}")]
    Unavailable(String),
    #[error("formato de audio no compatible: {0}")]
    UnsupportedFormat(String),
    #[error("transferencia incompleta ({received} de {expected} bytes)")]
    Incomplete { received: u64, expected: u64 },
    #[error("espacio insuficiente (requiere {required} bytes, disponible {available} bytes)")]
    InsufficientStorage { required: u64, available: u64 },
    #[error("permiso denegado al escribir en almacenamiento local: {0}")]
    PermissionDenied(String),
    #[error("descarga cancelada")]
    Cancelled,
    #[error("exportar en formato {0:?} requiere un transcodificador externo")]
    TranscoderRequired(ExportFormat),
    #[error("falló la transcodificación: {0}")]
    TranscodeFailed(String),
    #[error("falló el almacenamiento local · {0}")]
    Io(#[from] io::Error),
}

/// Output format for exporting verified offline collections.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    #[default]
    Original,
    Wav,
    Opus,
    Mp3,
    M4a,
}

impl ExportFormat {
    pub fn extension(self, content_type: Option<&str>) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Opus => "opus",
            Self::Mp3 => "mp3",
            Self::M4a => "m4a",
            Self::Original => match content_type {
                Some(ct) if ct.contains("wav") => "wav",
                Some(ct) if ct.contains("opus") => "opus",
                Some(ct) if ct.contains("mpeg") || ct.contains("mp3") => "mp3",
                Some(ct) if ct.contains("aac") || ct.contains("mp4") => "m4a",
                _ => "media",
            },
        }
    }
}

/// Metadata written alongside an exported audio track.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrackExportMetadata {
    pub title: String,
    #[serde(default)]
    pub artists: Vec<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub track_number: Option<u32>,
    #[serde(skip_serializing)]
    pub cover_art: Option<Vec<u8>>,
    #[serde(default)]
    pub cover_mime: Option<String>,
    #[serde(default)]
    pub lyrics: Option<crate::SongLyrics>,
}

/// One offline item to include in an album or playlist export.
#[derive(Debug, Clone)]
pub struct ExportItem {
    pub media_id: String,
    pub metadata: TrackExportMetadata,
}

/// Files generated for one exported item.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ExportedItem {
    pub media_id: String,
    pub audio_path: PathBuf,
    pub lyrics_path: Option<PathBuf>,
    pub cover_path: Option<PathBuf>,
    pub format: ExportFormat,
}

/// Summary returned after exporting an album or playlist.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ExportReport {
    pub title: String,
    pub output_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub items: Vec<ExportedItem>,
}

/// Optional encoder hook supplied by the consuming app for Opus/MP3 transcoding.
pub trait AudioTranscoder {
    fn transcode(
        &self,
        input: &[u8],
        format: ExportFormat,
        metadata: &TrackExportMetadata,
    ) -> Result<Vec<u8>, OfflineMediaError>;
}

// One writable store should own each directory. A guard also cleans up
// partially written data on cancellation and I/O errors.
struct PendingWrite<'a> {
    store: &'a OfflineMediaStore,
    id: &'a str,
    path: PathBuf,
}

impl Drop for PendingWrite<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        self.store
            .writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(self.id);
    }
}

impl OfflineMediaStore {
    fn begin_write<'a>(&'a self, id: &'a str) -> io::Result<PendingWrite<'a>> {
        let mut writing = self
            .writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !writing.insert(id.to_owned()) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "descarga en curso",
            ));
        }
        drop(writing);
        let pending = PendingWrite {
            store: self,
            id,
            path: self.root.join(format!("{}.part", stable_file_name(id))),
        };
        match fs::remove_file(&pending.path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        Ok(pending)
    }

    fn cached(&self, id: &str) -> Result<Option<OfflineMediaItem>, OfflineMediaError> {
        let Some(item) = self.get(id) else {
            return Ok(None);
        };
        match self.verify(&item, io::sink()) {
            Ok(()) => Ok(Some(item)),
            Err(OfflineMediaError::Corrupt | OfflineMediaError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Returns the storage root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns remaining disk budget excluding any existing entry for `media_id`.
    pub fn available_bytes(&self, media_id: &str) -> u64 {
        self.available(media_id)
    }

    /// Returns the canonical temporary `.part` path for a resumable download.
    pub fn part_path(&self, media_id: &str) -> PathBuf {
        self.root
            .join(format!("{}.part", stable_file_name(media_id)))
    }

    /// Verifies a completed `.part` file incrementally (size + SHA-256), atomically
    /// renames it into place, and updates `index.json`.
    pub fn commit_part(
        &self,
        media_id: &str,
        part_path: &Path,
        expected_bytes: Option<u64>,
        content_type: Option<String>,
        automatic: bool,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        if media_id.trim().is_empty()
            || media_id.len() > 256
            || media_id.chars().any(char::is_control)
        {
            return Err(OfflineMediaError::InvalidId);
        }
        let mut writing = self
            .writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !writing.insert(media_id.to_owned()) {
            return Err(OfflineMediaError::Io(io::Error::new(
                io::ErrorKind::WouldBlock,
                "descarga en curso",
            )));
        }
        drop(writing);
        struct WritingGuard<'a> {
            store: &'a OfflineMediaStore,
            id: &'a str,
        }
        impl Drop for WritingGuard<'_> {
            fn drop(&mut self) {
                self.store
                    .writing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(self.id);
            }
        }
        let _guard = WritingGuard {
            store: self,
            id: media_id,
        };

        let mut file = File::open(part_path).map_err(map_io_error)?;
        let mut hash = Context::new(&SHA256);
        let mut length = 0_u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buf).map_err(map_io_error)?;
            if read == 0 {
                break;
            }
            length = length.saturating_add(read as u64);
            hash.update(&buf[..read]);
        }
        if length == 0 {
            return Err(OfflineMediaError::Corrupt);
        }
        if let Some(expected) = expected_bytes
            && length != expected
        {
            return Err(OfflineMediaError::Incomplete {
                received: length,
                expected,
            });
        }
        // Do not call sync_all() on a read-only handle: on Windows FlushFileBuffers
        // requires write access and returns ERROR_ACCESS_DENIED (os error 5).
        // Writers sync the writable .part file before calling commit_part.
        drop(file);

        let file_name = stable_file_name(media_id);
        let item = OfflineMediaItem {
            media_id: media_id.to_owned(),
            file_name: file_name.clone(),
            bytes: length,
            sha256: Some(hash.finish().as_ref().try_into().unwrap()),
            content_type,
            automatic,
            stands_for: None,
            videos: Vec::new(),
            kept_for: Vec::new(),
            list_folder: None,
        };
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let used = items
            .values()
            .filter(|existing| existing.media_id != media_id)
            .map(|existing| existing.bytes)
            .sum::<u64>();
        let available = self.max_bytes.saturating_sub(used);
        if item.bytes > available {
            return Err(OfflineMediaError::InsufficientStorage {
                required: item.bytes,
                available,
            });
        }
        let final_path = self.root.join(&file_name);
        fs::rename(part_path, &final_path).map_err(map_io_error)?;
        let old = items.insert(media_id.to_owned(), item.clone());
        if let Err(error) = self.persist(&items) {
            if let Some(old) = old {
                items.insert(media_id.to_owned(), old);
            } else {
                items.remove(media_id);
            }
            let _ = fs::remove_file(&final_path);
            return Err(map_io_error(error));
        }
        crate::audio_cache::remove(media_id);
        Ok(item)
    }

    /// Removes orphaned `.part` files that are not associated with any active or paused download.
    pub fn cleanup_orphan_parts(&self, active_ids: &HashSet<String>) -> io::Result<usize> {
        let keep: HashSet<String> = active_ids
            .iter()
            .map(|id| format!("{}.part", stable_file_name(id)))
            .collect();
        let mut removed = 0usize;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.ends_with(".part") && !keep.contains(&name) && entry.file_type()?.is_file() {
                let _ = fs::remove_file(entry.path());
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn available(&self, id: &str) -> u64 {
        let items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.max_bytes.saturating_sub(
            items
                .values()
                .filter(|item| item.media_id != id)
                .map(|item| item.bytes)
                .sum(),
        )
    }

    fn commit(
        &self,
        pending: &PendingWrite<'_>,
        mut item: OfflineMediaItem,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let used = items
            .values()
            .filter(|existing| existing.media_id != pending.id)
            .map(|existing| existing.bytes)
            .sum::<u64>();
        if item.bytes > self.max_bytes.saturating_sub(used) {
            return Err(OfflineMediaError::LimitExceeded);
        }
        if let Some(existing) = items.get(pending.id) {
            item.automatic &= existing.automatic;
        }
        let final_path = self.root.join(&item.file_name);
        fs::rename(&pending.path, &final_path)?;
        let old = items.insert(pending.id.to_owned(), item.clone());
        if let Err(error) = self.persist(&items) {
            if let Some(old) = old {
                items.insert(pending.id.to_owned(), old);
            } else {
                items.remove(pending.id);
            }
            let _ = fs::remove_file(final_path);
            return Err(error.into());
        }
        Ok(item)
    }

    /// Exports an album or playlist from verified offline items.
    ///
    /// Always verifies length and SHA-256 integrity via `read_verified`. Writes
    /// sidecar `.lrc` lyrics, cover art, and a `metadata.json` manifest when
    /// metadata is supplied. With `local-playback`, `Opus` and `Mp3` can be
    /// encoded in-process from mono or stereo input. An explicit
    /// [`AudioTranscoder`] overrides the default encoder.
    pub fn export_collection(
        &self,
        output_dir: impl AsRef<Path>,
        title: &str,
        items: &[ExportItem],
        format: ExportFormat,
        transcoder: Option<&dyn AudioTranscoder>,
    ) -> Result<ExportReport, OfflineMediaError> {
        let output_dir = output_dir.as_ref().to_owned();
        fs::create_dir_all(&output_dir)?;
        let mut exported = Vec::with_capacity(items.len());
        let mut manifest_tracks = Vec::with_capacity(items.len());

        for (index, item) in items.iter().enumerate() {
            let meta_entry = self
                .get(&item.media_id)
                .ok_or(OfflineMediaError::NotFound)?;
            let raw_bytes = self.read_verified(&item.media_id)?;
            let audio_bytes = match format {
                ExportFormat::Original => raw_bytes,
                ExportFormat::Wav => {
                    let wav = if raw_bytes.len() >= 12
                        && &raw_bytes[0..4] == b"RIFF"
                        && &raw_bytes[8..12] == b"WAVE"
                    {
                        raw_bytes
                    } else if let Some(transcoder) = transcoder {
                        transcoder.transcode(&raw_bytes, format, &item.metadata)?
                    } else if let Some(encoded) = try_system_transcode(&raw_bytes, format)? {
                        encoded
                    } else {
                        return Err(OfflineMediaError::TranscoderRequired(format));
                    };
                    tags::embed_wav_info(&wav, &item.metadata)
                }
                ExportFormat::Opus => {
                    let opus = encode_export(&raw_bytes, format, &item.metadata, transcoder)?;
                    tags::embed_opus_tags(&opus, &item.metadata)
                }
                ExportFormat::Mp3 => {
                    let mp3 = encode_export(&raw_bytes, format, &item.metadata, transcoder)?;
                    tags::embed_id3v2(&mp3, &item.metadata)
                }
                ExportFormat::M4a => {
                    let m4a = if raw_bytes.len() >= 8 && &raw_bytes[4..8] == b"ftyp" {
                        raw_bytes
                    } else if let Some(transcoder) = transcoder {
                        transcoder.transcode(&raw_bytes, format, &item.metadata)?
                    } else if let Some(encoded) = try_system_transcode(&raw_bytes, format)? {
                        encoded
                    } else {
                        return Err(OfflineMediaError::TranscoderRequired(format));
                    };
                    tags::embed_mp4_tags(&m4a, &item.metadata)
                }
            };
            let track_num = item.metadata.track_number.unwrap_or((index + 1) as u32);
            let stem = format!(
                "{track_num:02} - {}",
                sanitize_filename(if item.metadata.title.trim().is_empty() {
                    &item.media_id
                } else {
                    item.metadata.title.trim()
                })
            );
            let ext = format.extension(meta_entry.content_type.as_deref());
            let audio_path = output_dir.join(format!("{stem}.{ext}"));
            write_atomic_bytes(&audio_path, &audio_bytes)?;

            let lyrics_path = if let Some(lyrics) = &item.metadata.lyrics {
                let lrc = lyrics.to_lrc();
                if !lrc.is_empty() {
                    let path = output_dir.join(format!("{stem}.lrc"));
                    write_atomic_bytes(&path, lrc.as_bytes())?;
                    Some(path)
                } else {
                    None
                }
            } else {
                None
            };

            let cover_path = if let Some(cover) = &item.metadata.cover_art {
                let cover_ext = match item.metadata.cover_mime.as_deref() {
                    Some(m) if m.contains("png") => "png",
                    Some(m) if m.contains("webp") => "webp",
                    _ => "jpg",
                };
                let path = output_dir.join(format!("{stem}.{cover_ext}"));
                write_atomic_bytes(&path, cover)?;
                Some(path)
            } else {
                None
            };

            manifest_tracks.push(serde_json::json!({
                "media_id": item.media_id,
                "track_number": track_num,
                "title": item.metadata.title,
                "artists": item.metadata.artists,
                "album": item.metadata.album,
                "format": format,
                "audio_file": audio_path.file_name().and_then(|n| n.to_str()),
                "lyrics_file": lyrics_path.as_ref().and_then(|p| p.file_name()).and_then(|n| n.to_str()),
                "cover_file": cover_path.as_ref().and_then(|p| p.file_name()).and_then(|n| n.to_str()),
            }));

            exported.push(ExportedItem {
                media_id: item.media_id.clone(),
                audio_path,
                lyrics_path,
                cover_path,
                format,
            });
        }

        let manifest_path = output_dir.join("metadata.json");
        let manifest_bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "title": title,
            "format": format,
            "tracks": manifest_tracks,
        }))
        .map_err(|error| io::Error::other(error.to_string()))?;
        write_atomic_bytes(&manifest_path, &manifest_bytes)?;

        Ok(ExportReport {
            title: title.to_owned(),
            output_dir,
            manifest_path,
            items: exported,
        })
    }

    /// Reads the indexed file, checking length and SHA-256 before returning bytes.
    /// Legacy entries without a digest are checked by length only.
    pub fn read_verified(&self, media_id: &str) -> Result<Vec<u8>, OfflineMediaError> {
        let item = self.get(media_id).ok_or(OfflineMediaError::NotFound)?;
        let mut bytes = Vec::new();
        self.verify(&item, &mut bytes)?;
        Ok(bytes)
    }

    fn verify(
        &self,
        item: &OfflineMediaItem,
        mut output: impl Write,
    ) -> Result<(), OfflineMediaError> {
        let path = self.root.join(&item.file_name);
        let metadata = fs::symlink_metadata(&path).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => OfflineMediaError::NotFound,
            _ => error.into(),
        })?;
        if !metadata.is_file() || metadata.len() != item.bytes || item.bytes == 0 {
            return Err(OfflineMediaError::Corrupt);
        }
        let mut file = File::open(path)?.take(item.bytes.saturating_add(1));
        let mut hash = Context::new(&SHA256);
        let mut buffer = [0; 16 * 1024];
        let mut length = 0;
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            length += n as u64;
            hash.update(&buffer[..n]);
            output.write_all(&buffer[..n])?;
        }
        if length != item.bytes
            || item
                .sha256
                .is_some_and(|expected| hash.finish().as_ref() != expected)
        {
            return Err(OfflineMediaError::Corrupt);
        }
        Ok(())
    }

    /// Opens a store in `directory`. `max_bytes` caps all saved media together.
    pub fn open(directory: impl AsRef<Path>, max_bytes: NonZeroUsize) -> io::Result<Self> {
        let root = directory.as_ref().to_owned();
        fs::create_dir_all(&root)?;
        let index = root.join(INDEX_FILE);
        let items = match fs::metadata(&index) {
            Ok(metadata) if metadata.len() > INDEX_MAX_BYTES => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "el índice offline supera 8 MiB",
                ));
            }
            Ok(_) => {
                let data = fs::read(index)?;
                let items: BTreeMap<String, OfflineMediaItem> = serde_json::from_slice(&data)
                    .map_err(|error| {
                        io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                    })?;
                if items.iter().any(|(id, item)| {
                    id != &item.media_id
                        || item.file_name != stable_file_name(id)
                        || item.bytes > max_bytes.get() as u64
                }) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "el índice offline contiene una entrada inválida",
                    ));
                }
                items
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error),
        };
        if items
            .values()
            .fold(0_u64, |sum, item| sum.saturating_add(item.bytes))
            > max_bytes.get() as u64
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "el índice offline excede el presupuesto configurado",
            ));
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|_| io::Error::other("no se pudo crear el cliente HTTP"))?;
        Ok(Self {
            root,
            max_bytes: max_bytes.get() as u64,
            http,
            writing: Mutex::default(),
            items: Mutex::new(items),
        })
    }

    /// Downloads a URL without account credentials and stores its bytes.
    pub async fn download(
        &self,
        media_id: &str,
        url: &str,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        self.download_with_policy(media_id, url, false).await
    }

    /// Refreshes a caller-selected set of automatic downloads.
    ///
    /// The app calls this after refreshing its subscription or playlist data.
    /// It keeps manual downloads and removes stale automatic ones.
    pub async fn synchronize_smart_downloads(
        &self,
        candidates: &[OfflineDownloadCandidate],
        max_items: usize,
    ) -> Result<Vec<OfflineMediaItem>, OfflineMediaError> {
        let mut seen = HashSet::new();
        let selected: Vec<_> = candidates
            .iter()
            .filter(|candidate| {
                !candidate.media_id.trim().is_empty() && seen.insert(candidate.media_id.as_str())
            })
            .take(max_items.min(1_000))
            .collect();
        let wanted: HashSet<_> = selected
            .iter()
            .map(|candidate| candidate.media_id.as_str())
            .collect();
        for stale in self
            .list()
            .into_iter()
            .filter(|item| item.automatic && !wanted.contains(item.media_id.as_str()))
        {
            self.remove(&stale.media_id)?;
        }
        let mut synced = Vec::with_capacity(selected.len());
        for candidate in selected {
            let item = if let Some(item) = self.get(&candidate.media_id)
                && self.path_for(&candidate.media_id).is_some()
            {
                item
            } else {
                self.download_with_policy(&candidate.media_id, &candidate.url, true)
                    .await?
            };
            synced.push(item);
        }
        Ok(synced)
    }

    async fn download_with_policy(
        &self,
        media_id: &str,
        url: &str,
        automatic: bool,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        if media_id.trim().is_empty()
            || media_id.len() > 512
            || media_id.chars().any(char::is_control)
        {
            return Err(OfflineMediaError::InvalidId);
        }
        let url = reqwest::Url::parse(url).map_err(|_| OfflineMediaError::InvalidUrl)?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(OfflineMediaError::InvalidUrl);
        }
        let pending = self.begin_write(media_id)?;
        if let Some(existing) = self.cached(media_id)? {
            return Ok(existing);
        }
        let available = self.available(media_id);
        if available == 0 {
            return Err(OfflineMediaError::LimitExceeded);
        }
        let response = self.http.get(url).send().await.map_err(map_reqwest_error)?;
        if !response.status().is_success() {
            return Err(OfflineMediaError::HttpStatus(response.status().as_u16()));
        }
        let expected_length = response.content_length();
        if expected_length.is_some_and(|length| length > available) {
            return Err(OfflineMediaError::InsufficientStorage {
                required: expected_length.unwrap_or(0),
                available,
            });
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let file_name = stable_file_name(media_id);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&pending.path)
            .map_err(map_io_error)?;
        let mut response = response;
        let mut length = 0_u64;
        let mut hash = Context::new(&SHA256);
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => {
                    drop(file);
                    return Err(map_reqwest_error(error));
                }
            };
            length = length.saturating_add(chunk.len() as u64);
            if length > available {
                drop(file);
                return Err(OfflineMediaError::InsufficientStorage {
                    required: length,
                    available,
                });
            }
            hash.update(&chunk);
            file.write_all(&chunk).map_err(map_io_error)?;
        }
        if length == 0 {
            drop(file);
            return Err(OfflineMediaError::Corrupt);
        }
        if let Some(expected) = expected_length
            && length != expected
        {
            drop(file);
            return Err(OfflineMediaError::Incomplete {
                received: length,
                expected,
            });
        }
        file.sync_all()?;
        drop(file);

        let item = OfflineMediaItem {
            media_id: media_id.to_owned(),
            file_name,
            bytes: length,
            sha256: Some(hash.finish().as_ref().try_into().unwrap()),
            content_type,
            automatic,
            stands_for: None,
            videos: Vec::new(),
            kept_for: Vec::new(),
            list_folder: None,
        };
        let saved = self.commit(&pending, item)?;
        // Avoid holding a duplicate entry in the streaming LRU cache once downloaded offline.
        crate::audio_cache::remove(media_id);
        Ok(saved)
    }

    /// Stores audio bytes resolved by another SDK subsystem, such as YouTube AAC.
    pub fn save_bytes(
        &self,
        media_id: &str,
        bytes: &[u8],
        content_type: Option<&str>,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        self.save_bytes_with_policy(media_id, bytes, content_type, false)
    }

    fn save_bytes_with_policy(
        &self,
        media_id: &str,
        bytes: &[u8],
        content_type: Option<&str>,
        automatic: bool,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        if media_id.trim().is_empty()
            || media_id.len() > 512
            || media_id.chars().any(char::is_control)
        {
            return Err(OfflineMediaError::InvalidId);
        }
        if bytes.is_empty() {
            return Err(OfflineMediaError::LimitExceeded);
        }
        let pending = self.begin_write(media_id)?;
        if let Some(existing) = self.cached(media_id)? {
            return Ok(existing);
        }
        if bytes.len() as u64 > self.available(media_id) {
            return Err(OfflineMediaError::LimitExceeded);
        }
        let file_name = stable_file_name(media_id);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&pending.path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);

        let item = OfflineMediaItem {
            media_id: media_id.to_owned(),
            file_name,
            bytes: bytes.len() as u64,
            sha256: Some(
                ring::digest::digest(&SHA256, bytes)
                    .as_ref()
                    .try_into()
                    .unwrap(),
            ),
            content_type: content_type.map(str::to_owned),
            automatic,
            stands_for: None,
            videos: Vec::new(),
            kept_for: Vec::new(),
            list_folder: None,
        };
        let saved = self.commit(&pending, item)?;
        // Avoid holding a duplicate entry in the streaming LRU cache once downloaded offline.
        crate::audio_cache::remove(media_id);
        Ok(saved)
    }

    /// Downloads a YouTube Music AAC source for offline playback.
    ///
    /// Requires `native-youtube`; the service must allow anonymous playback and
    /// the resulting AAC source must fit within the native-source size limit.
    #[cfg(feature = "native-youtube")]
    pub async fn download_youtube_music(
        &self,
        video_id: &str,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        self.download_youtube_music_with_policy(video_id, false)
            .await
    }

    /// Synchronizes automatic offline downloads from an ordered list of video IDs.
    ///
    /// Call this when the app refreshes its library or podcast subscriptions.
    #[cfg(feature = "native-youtube")]
    pub async fn synchronize_youtube_smart_downloads(
        &self,
        video_ids: &[String],
        max_items: usize,
    ) -> Result<Vec<OfflineMediaItem>, OfflineMediaError> {
        let mut seen = HashSet::new();
        let selected: Vec<_> = video_ids
            .iter()
            .filter(|id| seen.insert(id.as_str()))
            .take(max_items.min(1_000))
            .collect();
        let wanted: HashSet<_> = selected.iter().map(|id| id.as_str()).collect();
        for stale in self
            .list()
            .into_iter()
            .filter(|item| item.automatic && !wanted.contains(item.media_id.as_str()))
        {
            self.remove(&stale.media_id)?;
        }
        let mut synced = Vec::with_capacity(selected.len());
        for video_id in selected {
            let item = if let Some(item) = self.get(video_id)
                && self.path_for(video_id).is_some()
            {
                item
            } else {
                self.download_youtube_music_with_policy(video_id, true)
                    .await?
            };
            synced.push(item);
        }
        Ok(synced)
    }

    #[cfg(feature = "native-youtube")]
    async fn download_youtube_music_with_policy(
        &self,
        video_id: &str,
        automatic: bool,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        let bytes = crate::native_source::load_aac(video_id, false)
            .await
            .map_err(|error| match error {
                crate::native_source::NativeSourceError::InvalidId => OfflineMediaError::InvalidId,
                _ => OfflineMediaError::Transport,
            })?;
        self.save_bytes_with_policy(video_id, &bytes, Some("audio/aac"), automatic)
    }

    /// Returns the indexed metadata for one media ID.
    pub fn get(&self, media_id: &str) -> Option<OfflineMediaItem> {
        self.items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(media_id)
            .cloned()
    }

    /// Returns all saved media metadata, ordered by media ID.
    pub fn list(&self) -> Vec<OfflineMediaItem> {
        self.items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Resolves a media ID to its local path for offline playback.
    pub fn path_for(&self, media_id: &str) -> Option<PathBuf> {
        let item = self.get(media_id)?;
        self.verify(&item, io::sink()).ok()?;
        Some(self.root.join(item.file_name))
    }

    /// Resolves a music video ID either directly or via a song download mapped through
    /// `stands_for`/`videos` (`link_video_version`).
    pub fn resolve_path_for_video(&self, video_id: &str) -> Option<PathBuf> {
        if let Some(path) = self.path_for(video_id) {
            return Some(path);
        }
        let mapped_id = {
            let items = self
                .items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            items
                .values()
                .find(|item| {
                    item.stands_for.as_deref() == Some(video_id)
                        || item.videos.iter().any(|v| v == video_id)
                })
                .map(|item| item.media_id.clone())
        }?;
        self.path_for(&mapped_id)
    }

    /// Associates a music video ID with an already-downloaded song entry so offline
    /// playback serves the song version without downloading the video twice.
    pub fn link_video_version(&self, song_media_id: &str, video_id: &str) -> io::Result<bool> {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(item) = items.get_mut(song_media_id) else {
            return Ok(false);
        };
        if item.stands_for.is_none() {
            item.stands_for = Some(video_id.to_owned());
        } else if item.stands_for.as_deref() != Some(video_id)
            && !item.videos.iter().any(|v| v == video_id)
        {
            item.videos.push(video_id.to_owned());
        }
        self.persist(&items)?;
        Ok(true)
    }

    /// Marks an item as retained by `playlist_id` (for automatic playlist/liked sync).
    pub fn retain_for_playlist(&self, media_id: &str, playlist_id: &str) -> io::Result<bool> {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(item) = items.get_mut(media_id) else {
            return Ok(false);
        };
        if !item.kept_for.iter().any(|p| p == playlist_id) {
            item.kept_for.push(playlist_id.to_owned());
            self.persist(&items)?;
        }
        Ok(true)
    }

    /// Removes `playlist_id` from an item's `kept_for` set. Deletes the file ONLY when
    /// the entry is `automatic` and no other playlist still keeps it.
    pub fn release_from_playlist(&self, media_id: &str, playlist_id: &str) -> io::Result<bool> {
        let should_remove = {
            let mut items = self
                .items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(item) = items.get_mut(media_id) else {
                return Ok(false);
            };
            let prev = item.kept_for.len();
            item.kept_for.retain(|p| p != playlist_id);
            let remove_now = item.automatic && item.kept_for.is_empty();
            if item.kept_for.len() != prev && !remove_now {
                self.persist(&items)?;
            }
            remove_now
        };
        if should_remove {
            self.remove(media_id)
        } else {
            Ok(false)
        }
    }

    /// Assigns an optional relative folder (`per_list`/`per_artist`) to an entry's metadata.
    pub fn set_list_folder(
        &self,
        media_id: &str,
        layout: FolderLayout,
        list_title: &str,
        artist: Option<&str>,
    ) -> io::Result<Option<PathBuf>> {
        let folder = resolve_list_folder(layout, list_title, artist);
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(item) = items.get_mut(media_id) else {
            return Ok(None);
        };
        item.list_folder = folder.as_ref().map(|p| p.to_string_lossy().into_owned());
        self.persist(&items)?;
        Ok(folder)
    }

    /// Deletes an item from the index and disk.
    pub fn remove(&self, media_id: &str) -> io::Result<bool> {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(item) = items.remove(media_id) else {
            return Ok(false);
        };
        if let Err(error) = self.persist(&items) {
            items.insert(media_id.to_owned(), item);
            return Err(error);
        }
        match fs::remove_file(self.root.join(item.file_name)) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn persist(&self, items: &BTreeMap<String, OfflineMediaItem>) -> io::Result<()> {
        let bytes =
            serde_json::to_vec(items).map_err(|error| io::Error::other(error.to_string()))?;
        if bytes.len() as u64 > INDEX_MAX_BYTES {
            return Err(io::Error::other("el índice offline supera 8 MiB"));
        }
        let index = self.root.join(INDEX_FILE);
        let temporary = self.root.join("index.json.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, index)
    }
}

impl std::fmt::Debug for OfflineMediaStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OfflineMediaStore")
            .field("root", &self.root)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

fn encode_export(
    input: &[u8],
    format: ExportFormat,
    metadata: &TrackExportMetadata,
    transcoder: Option<&dyn AudioTranscoder>,
) -> Result<Vec<u8>, OfflineMediaError> {
    if let Some(transcoder) = transcoder {
        return transcoder.transcode(input, format, metadata);
    }
    #[cfg(feature = "local-playback")]
    {
        transcode::encode(input, format).map_err(OfflineMediaError::TranscodeFailed)
    }
    #[cfg(not(feature = "local-playback"))]
    {
        try_system_transcode(input, format)?.ok_or(OfflineMediaError::TranscoderRequired(format))
    }
}

fn try_system_transcode(
    input: &[u8],
    format: ExportFormat,
) -> Result<Option<Vec<u8>>, OfflineMediaError> {
    let ext = match format {
        ExportFormat::Wav => "wav",
        ExportFormat::Opus => "opus",
        ExportFormat::Mp3 => "mp3",
        ExportFormat::M4a => "m4a",
        ExportFormat::Original => return Ok(None),
    };
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let in_path = std::env::temp_dir().join(format!("paint-core-in-{nonce}.media"));
    let out_path = std::env::temp_dir().join(format!("paint-core-out-{nonce}.{ext}"));
    let run = std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !matches!(run, Ok(status) if status.success()) {
        return Ok(None);
    }
    std::fs::write(&in_path, input)?;
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.arg("-y")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(&in_path);
    match format {
        ExportFormat::Opus => {
            cmd.args(["-c:a", "libopus", "-b:a", "128k"]);
        }
        ExportFormat::Mp3 => {
            cmd.args(["-c:a", "libmp3lame", "-q:a", "2"]);
        }
        ExportFormat::Wav => {
            cmd.args(["-c:a", "pcm_s16le"]);
        }
        ExportFormat::M4a => {
            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        }
        ExportFormat::Original => {}
    }
    let status = cmd.arg(&out_path).status();
    let _ = std::fs::remove_file(&in_path);
    let result = match status {
        Ok(status) if status.success() => std::fs::read(&out_path).map(Some).map_err(Into::into),
        Ok(status) => Err(OfflineMediaError::TranscodeFailed(format!(
            "ffmpeg finalizó con código {status}"
        ))),
        Err(error) => Err(OfflineMediaError::TranscodeFailed(error.to_string())),
    };
    let _ = std::fs::remove_file(&out_path);
    result
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "track".to_owned()
    } else {
        trimmed.chars().take(120).collect()
    }
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("export.tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)
}

fn stable_file_name(media_id: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, media_id.as_bytes());
    let mut name = String::with_capacity(digest.as_ref().len() * 2 + 4);
    name.push_str("m-");
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(name, "{byte:02x}");
    }
    name.push_str(".media");
    name
}

pub(crate) fn map_reqwest_error(error: reqwest::Error) -> OfflineMediaError {
    // Never include URLs, query parameters, or credentials in error diagnostics.
    if error.is_timeout() {
        return OfflineMediaError::Timeout("la red no respondió a tiempo".to_owned());
    }
    let reason = if error.is_connect() {
        "error de conexión"
    } else if error.is_body() {
        "cuerpo de respuesta interrumpido"
    } else if error.is_decode() {
        "respuesta malformada"
    } else if error.is_request() {
        "solicitud HTTP inválida"
    } else {
        "error de transporte"
    };
    OfflineMediaError::TransportDetail(reason.to_owned())
}

pub(crate) fn map_io_error(error: io::Error) -> OfflineMediaError {
    match error.kind() {
        io::ErrorKind::PermissionDenied => OfflineMediaError::PermissionDenied(error.to_string()),
        io::ErrorKind::StorageFull => OfflineMediaError::InsufficientStorage {
            required: 0,
            available: 0,
        },
        _ => OfflineMediaError::Io(error),
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    #[test]
    fn maps_video_versions_tracks_kept_for_and_resolves_folders() {
        let dir =
            std::env::temp_dir().join(format!("paint-core-offline-meta-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = OfflineMediaStore::open(&dir, NonZeroUsize::new(1024 * 1024).unwrap()).unwrap();
        let data = b"fake-audio-payload";
        store
            .save_bytes_with_policy("song_auto01", data, Some("audio/mp4"), true)
            .unwrap();
        store
            .save_bytes_with_policy("song_manu01", data, Some("audio/mp4"), false)
            .unwrap();

        assert!(
            store
                .link_video_version("song_auto01", "mv_video_01")
                .unwrap()
        );
        assert_eq!(
            store.resolve_path_for_video("mv_video_01"),
            store.path_for("song_auto01")
        );

        store.retain_for_playlist("song_auto01", "PL1").unwrap();
        store.retain_for_playlist("song_auto01", "PL2").unwrap();
        assert!(!store.release_from_playlist("song_auto01", "PL1").unwrap());
        assert!(store.path_for("song_auto01").is_some());
        assert!(store.release_from_playlist("song_auto01", "PL2").unwrap());
        assert!(store.path_for("song_auto01").is_none());

        // Manual downloads are never deleted when released from playlists.
        store.retain_for_playlist("song_manu01", "PL1").unwrap();
        assert!(!store.release_from_playlist("song_manu01", "PL1").unwrap());
        assert!(store.path_for("song_manu01").is_some());

        assert_eq!(
            resolve_list_folder(FolderLayout::Flat, "Album", Some("Artist")),
            None
        );
        assert_eq!(
            resolve_list_folder(FolderLayout::ByList, "My:Album?", None),
            Some(PathBuf::from("My_Album_"))
        );
        assert_eq!(
            resolve_list_folder(FolderLayout::ByArtistAndList, "Album", Some("Artist")),
            Some(PathBuf::from("Artist").join("Album"))
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
