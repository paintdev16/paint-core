//! Opt-in persistent LRU disk cache for fully streamed progressive audio tracks.
//!
//! Each entry is stored as `<video_id>.cache`:
//! `magic (7 bytes) | header_len (u32 LE) | JSON metadata | raw audio bytes`.
//!
//! - Disabled until [`configure`] enables it with a target directory.
//! - [`clear`] bumps an atomic epoch so writes begun before a clear are discarded.
//! - Only complete streams whose leading bytes match MP4/WebM/Ogg audio are stored.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 7] = b"pmac\x001\n";
const EXT: &str = ".cache";
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_ENTRY_BYTES: u64 = 40 * 1024 * 1024;
const DEFAULT_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const TRIM_EVERY_WRITES: usize = 10;

/// Metadata stored alongside each cached audio file.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AudioCacheHeader {
    pub video_id: String,
    pub codec: String,
    #[serde(default)]
    pub itag: Option<u32>,
    pub bitrate_bps: Option<u32>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    pub duration_ms: Option<u64>,
    pub loudness_db: Option<f32>,
    #[serde(default)]
    pub premium: bool,
    pub written_unix: u64,
}

#[derive(Debug, Clone)]
struct CacheConfig {
    dir: Option<PathBuf>,
    enabled: bool,
    cap_bytes: u64,
}

static CONFIG: RwLock<CacheConfig> = RwLock::new(CacheConfig {
    dir: None,
    enabled: false,
    cap_bytes: DEFAULT_CAP_BYTES,
});
static ENABLED: AtomicBool = AtomicBool::new(false);
static EPOCH: AtomicU64 = AtomicU64::new(0);
static WRITES_SINCE_TRIM: AtomicUsize = AtomicUsize::new(0);
static OFFLINE_CHECK: RwLock<Option<std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>>> =
    RwLock::new(None);

/// Registers an optional predicate used to avoid caching tracks already stored offline.
#[allow(dead_code)]
pub fn set_offline_checker(checker: Option<std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>>) {
    *OFFLINE_CHECK.write().unwrap_or_else(|e| e.into_inner()) = checker;
}

pub fn is_offline_indexed(video_id: &str) -> bool {
    OFFLINE_CHECK
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|check| check(video_id))
}

/// Configures the persistent LRU audio cache. Trims immediately when enabled.
pub fn configure(dir: impl Into<PathBuf>, enabled: bool, cap_bytes: u64) {
    let dir = dir.into();
    let cap = if cap_bytes == 0 {
        DEFAULT_CAP_BYTES
    } else {
        cap_bytes
    };
    if enabled {
        let _ = fs::create_dir_all(&dir);
    }
    {
        let mut cfg = CONFIG.write().unwrap_or_else(|e| e.into_inner());
        cfg.dir = Some(dir.clone());
        cfg.enabled = enabled;
        cfg.cap_bytes = cap;
    }
    ENABLED.store(enabled, Ordering::Release);
    if enabled {
        trim_dir(&dir, cap);
    }
}

/// Returns the current cache epoch. Pass it to [`put`] so concurrent [`clear`]
/// calls safely drop stale writes.
pub fn current_epoch() -> u64 {
    EPOCH.load(Ordering::Acquire)
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Deletes every cached entry and invalidates in-flight writes.
pub fn clear() {
    EPOCH.fetch_add(1, Ordering::AcqRel);
    let dir = CONFIG.read().unwrap_or_else(|e| e.into_inner()).dir.clone();
    let Some(dir) = dir else { return };
    for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "cache" || e == "tmp") {
            let _ = fs::remove_file(path);
        }
    }
}

/// Removes a single entry (for example, once a track is saved as an offline download).
pub fn remove(video_id: &str) {
    if !crate::is_youtube_video_id(video_id) {
        return;
    }
    let dir = CONFIG.read().unwrap_or_else(|e| e.into_inner()).dir.clone();
    if let Some(dir) = dir {
        let _ = fs::remove_file(entry_path(&dir, video_id));
    }
}

/// Looks up a cached complete audio file, updating its modification time for LRU.
pub fn get(video_id: &str) -> Option<(AudioCacheHeader, Vec<u8>)> {
    if !is_enabled() || !crate::is_youtube_video_id(video_id) {
        return None;
    }
    let dir = CONFIG
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .dir
        .clone()?;
    let path = entry_path(&dir, video_id);
    let mut file = File::open(&path).ok()?;
    let mut magic = [0u8; 7];
    file.read_exact(&mut magic).ok()?;
    if &magic != MAGIC {
        return None;
    }
    let mut len_buf = [0u8; 4];
    file.read_exact(&mut len_buf).ok()?;
    let header_len = u32::from_le_bytes(len_buf) as usize;
    if header_len == 0 || header_len > MAX_HEADER_BYTES {
        return None;
    }
    let mut header_bytes = vec![0u8; header_len];
    file.read_exact(&mut header_bytes).ok()?;
    let header: AudioCacheHeader = serde_json::from_slice(&header_bytes).ok()?;
    if header.video_id != video_id {
        return None;
    }
    let mut audio = Vec::new();
    file.read_to_end(&mut audio).ok()?;
    if audio.is_empty() || !looks_like_audio(&audio) {
        return None;
    }
    // Touch mtime so LRU keeps recently replayed songs.
    if let Ok(mut f) = File::options().write(true).open(&path) {
        let _ = f.set_modified(SystemTime::now());
        let _ = f.seek(SeekFrom::Start(0));
    }
    Some((header, audio))
}

/// Stores a complete progressive audio file if the cache is enabled and `epoch` matches.
pub fn put(epoch: u64, header: AudioCacheHeader, audio: &[u8]) -> bool {
    if !is_enabled()
        || EPOCH.load(Ordering::Acquire) != epoch
        || !crate::is_youtube_video_id(&header.video_id)
        || is_offline_indexed(&header.video_id)
        || audio.is_empty()
        || (audio.len() as u64) > MAX_ENTRY_BYTES
        || !looks_like_audio(audio)
    {
        return false;
    }
    let (dir, cap) = {
        let cfg = CONFIG.read().unwrap_or_else(|e| e.into_inner());
        if !cfg.enabled {
            return false;
        }
        let Some(dir) = cfg.dir.clone() else {
            return false;
        };
        (dir, cfg.cap_bytes)
    };
    let Ok(header_bytes) = serde_json::to_vec(&header) else {
        return false;
    };
    if header_bytes.len() > MAX_HEADER_BYTES {
        return false;
    }
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let target = entry_path(&dir, &header.video_id);
    let tmp = dir.join(format!("{}.tmp", header.video_id));
    let written = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(MAGIC)?;
        f.write_all(&(header_bytes.len() as u32).to_le_bytes())?;
        f.write_all(&header_bytes)?;
        f.write_all(audio)?;
        f.sync_all()?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if EPOCH.load(Ordering::Acquire) != epoch {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if WRITES_SINCE_TRIM.fetch_add(1, Ordering::AcqRel) + 1 >= TRIM_EVERY_WRITES {
        WRITES_SINCE_TRIM.store(0, Ordering::Release);
        trim_dir(&dir, cap);
    }
    true
}

fn entry_path(dir: &Path, video_id: &str) -> PathBuf {
    dir.join(format!("{video_id}{EXT}"))
}

/// Checks container magic bytes for MP4 (`ftyp`), WebM/MKV (`EBML`), or Ogg (`OggS`).
pub(crate) fn looks_like_audio(bytes: &[u8]) -> bool {
    (bytes.len() >= 8 && &bytes[4..8] == b"ftyp")
        || (bytes.len() >= 4 && bytes[0..4] == [0x1A, 0x45, 0xDF, 0xA3])
        || (bytes.len() >= 4 && &bytes[0..4] == b"OggS")
}

/// Removes least-recently-used `.cache` files until total bytes fit within `cap_bytes`.
fn trim_dir(dir: &Path, cap_bytes: u64) {
    let mut entries: Vec<(SystemTime, u64, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("cache") {
                return None;
            }
            let meta = entry.metadata().ok()?;
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            Some((modified, meta.len(), path))
        })
        .collect();
    let mut total: u64 = entries.iter().map(|(_, len, _)| *len).sum();
    if total <= cap_bytes {
        return;
    }
    // Oldest first.
    entries.sort_by_key(|(modified, _, _)| *modified);
    for (_, len, path) in entries {
        if total <= cap_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cache_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "paint-core-audio-cache-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trips_entry_and_respects_clear_epoch() {
        let dir = temp_cache_dir("roundtrip");
        configure(&dir, true, 1024 * 1024);
        let epoch = current_epoch();
        let header = AudioCacheHeader {
            video_id: "dQw4w9WgXcQ".into(),
            codec: "aac".into(),
            itag: Some(140),
            bitrate_bps: Some(128_000),
            sample_rate: Some(44_100),
            duration_ms: Some(213_000),
            loudness_db: Some(-1.5),
            premium: false,
            written_unix: 1_700_000_000,
        };
        let payload = b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00M4A mp42";
        assert!(put(epoch, header.clone(), payload));
        let (got_header, got_audio) = get("dQw4w9WgXcQ").expect("cached entry");
        assert_eq!(got_header, header);
        assert_eq!(got_audio, payload);

        clear();
        assert!(get("dQw4w9WgXcQ").is_none());
        // A stale write from before `clear()` must be ignored.
        assert!(!put(epoch, header, payload));
        configure(&dir, false, 1024 * 1024);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trims_oldest_entries_beyond_cap() {
        let dir = temp_cache_dir("trim");
        let older = dir.join("aaaaaaaaaaa.cache");
        let newer = dir.join("bbbbbbbbbbb.cache");
        fs::write(&older, vec![0u8; 200]).unwrap();
        fs::write(&newer, vec![0u8; 200]).unwrap();
        File::options()
            .write(true)
            .open(&older)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_001))
            .unwrap();
        File::options()
            .write(true)
            .open(&newer)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_050))
            .unwrap();
        trim_dir(&dir, 250);
        assert!(!older.exists());
        assert!(newer.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
