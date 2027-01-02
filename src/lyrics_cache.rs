//! Persistent gzip LRU lyrics cache with separate non-evicting custom/local lyrics storage.
//!
//! Mirrors `grapedjuice/aeri`'s `src/lyrics_cache.rs`:
//! - `<video_id>.json.gz` files capped at 50 MiB LRU.
//! - Separate TTL for found lyrics (7 days) vs. "no lyrics" misses (24 hours).
//! - Dedicated `custom_dir` for user-chosen or local `.lrc` lyrics that LRU never evicts.
//! - Atomic temp-write + rename; corrupt entries act as misses without failing playback.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};

use crate::{LyricLine, SongLyrics};

const VERSION: u32 = 1;
const CUSTOM_VERSION: u32 = 1;
const DEFAULT_CAP_BYTES: u64 = 50 * 1024 * 1024;
const SWEEP_EVERY: u32 = 25;
pub const DEFAULT_TTL_FOUND_SECS: u64 = 7 * 24 * 3600;
pub const DEFAULT_TTL_NONE_SECS: u64 = 24 * 3600;

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    version: u32,
    saved_unix: u64,
    video_id: String,
    lyrics: Option<SongLyrics>,
}

#[derive(Serialize, Deserialize)]
struct CustomEntry {
    version: u32,
    video_id: String,
    lyrics: SongLyrics,
}

/// Disk-backed gzip lyrics cache with an independent non-evicting custom directory.
pub struct LyricsDiskCache {
    dir: PathBuf,
    custom_dir: PathBuf,
    cap_bytes: u64,
    ttl_found_secs: u64,
    ttl_none_secs: u64,
    writes: AtomicU32,
}

impl LyricsDiskCache {
    pub fn new(dir: impl Into<PathBuf>, custom_dir: impl Into<PathBuf>) -> Self {
        Self::with_limits(
            dir,
            custom_dir,
            DEFAULT_CAP_BYTES,
            DEFAULT_TTL_FOUND_SECS,
            DEFAULT_TTL_NONE_SECS,
        )
    }

    pub fn with_limits(
        dir: impl Into<PathBuf>,
        custom_dir: impl Into<PathBuf>,
        cap_bytes: u64,
        ttl_found_secs: u64,
        ttl_none_secs: u64,
    ) -> Self {
        Self {
            dir: dir.into(),
            custom_dir: custom_dir.into(),
            cap_bytes: cap_bytes.max(1024),
            ttl_found_secs,
            ttl_none_secs,
            writes: AtomicU32::new(0),
        }
    }

    fn safe_video_id(video_id: &str) -> bool {
        !video_id.is_empty()
            && video_id.len() <= 32
            && video_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    fn entry_path(&self, video_id: &str) -> Option<PathBuf> {
        Self::safe_video_id(video_id).then(|| self.dir.join(format!("{video_id}.json.gz")))
    }

    fn custom_path(&self, video_id: &str) -> Option<PathBuf> {
        Self::safe_video_id(video_id).then(|| self.custom_dir.join(format!("{video_id}.json.gz")))
    }

    /// Loads user-saved custom or local lyrics. Never expires and is never evicted by `sweep`.
    pub fn load_custom(&self, video_id: &str) -> Option<SongLyrics> {
        let path = self.custom_path(video_id)?;
        let bytes = fs::read(path).ok()?;
        let entry: CustomEntry = decode_gzip(&bytes)?;
        (entry.version == CUSTOM_VERSION && entry.video_id == video_id).then_some(entry.lyrics)
    }

    pub fn save_custom(&self, video_id: &str, lyrics: &SongLyrics) -> Result<(), String> {
        let path = self
            .custom_path(video_id)
            .ok_or_else(|| "video_id inválido".to_owned())?;
        let entry = CustomEntry {
            version: CUSTOM_VERSION,
            video_id: video_id.to_owned(),
            lyrics: lyrics.clone(),
        };
        let bytes =
            encode_gzip(&entry).ok_or_else(|| "no se pudieron comprimir las letras".to_owned())?;
        write_atomic(&path, &bytes)
    }

    pub fn remove_custom(&self, video_id: &str) {
        if let Some(path) = self.custom_path(video_id) {
            let _ = fs::remove_file(path);
        }
    }

    /// Looks up cached lyrics. Returns:
    /// - `Some(Some(lyrics))` on a fresh found hit,
    /// - `Some(None)` on a fresh negative hit ("no lyrics"),
    /// - `None` on a miss, expired entry, or corrupt file.
    pub fn load(&self, video_id: &str) -> Option<Option<SongLyrics>> {
        self.load_at(video_id, now_unix())
    }

    pub fn load_at(&self, video_id: &str, now: u64) -> Option<Option<SongLyrics>> {
        let path = self.entry_path(video_id)?;
        let bytes = fs::read(&path).ok()?;
        let entry: CacheEntry = decode_gzip(&bytes)?;
        if entry.version != VERSION || entry.video_id != video_id {
            return None;
        }
        let ttl = if entry.lyrics.is_some() {
            self.ttl_found_secs
        } else {
            self.ttl_none_secs
        };
        if now.saturating_sub(entry.saved_unix) > ttl {
            return None;
        }
        if let Ok(file) = fs::File::options().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
        Some(entry.lyrics)
    }

    /// Saves a cache entry (`lyrics = None` records a confirmed miss).
    /// Only cache when all queried providers succeeded and track duration was known.
    pub fn save(&self, video_id: &str, lyrics: Option<&SongLyrics>) {
        self.save_at(video_id, lyrics, now_unix());
    }

    pub fn save_at(&self, video_id: &str, lyrics: Option<&SongLyrics>, now: u64) {
        let Some(path) = self.entry_path(video_id) else {
            return;
        };
        let entry = CacheEntry {
            version: VERSION,
            saved_unix: now,
            video_id: video_id.to_owned(),
            lyrics: lyrics.cloned(),
        };
        let Some(bytes) = encode_gzip(&entry) else {
            return;
        };
        if write_atomic(&path, &bytes).is_ok()
            && self.writes.fetch_add(1, Ordering::AcqRel) + 1 >= SWEEP_EVERY
        {
            self.writes.store(0, Ordering::Release);
            self.sweep();
        }
    }

    /// Removes least-recently-used entries from `dir` only (never touches `custom_dir`).
    pub fn sweep(&self) {
        let mut entries: Vec<(SystemTime, u64, PathBuf)> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                if path.extension().and_then(|s| s.to_str()) != Some("gz") {
                    return None;
                }
                let meta = e.metadata().ok()?;
                Some((meta.modified().unwrap_or(UNIX_EPOCH), meta.len(), path))
            })
            .collect();
        let mut total: u64 = entries.iter().map(|(_, len, _)| *len).sum();
        if total <= self.cap_bytes {
            return;
        }
        entries.sort_by_key(|(mtime, _, _)| *mtime);
        for (_, len, path) in entries {
            if total <= self.cap_bytes {
                break;
            }
            if fs::remove_file(path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }

    /// Clears disposable cache entries while keeping `custom_dir` intact.
    pub fn clear_cache(&self) {
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "gz" || e == "tmp") {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Parses local `.lrc` text into line-synced `SongLyrics`, or plain text when no timestamps exist.
pub fn parse_local_lrc(text: &str) -> Option<SongLyrics> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    for raw in trimmed.lines() {
        let mut rest = raw.trim();
        let mut stamps = Vec::new();
        while rest.starts_with('[')
            && let Some(end) = rest.find(']')
        {
            let tag = &rest[1..end];
            if let Some(ms) = parse_lrc_timestamp(tag) {
                stamps.push(ms);
                rest = &rest[end + 1..];
            } else {
                break;
            }
        }
        let body = rest.trim();
        if !stamps.is_empty() && !body.is_empty() {
            for start_ms in stamps {
                lines.push(LyricLine {
                    start_ms,
                    text: body.to_owned(),
                });
            }
        }
    }
    if lines.is_empty() {
        return Some(SongLyrics {
            source: Some("local_plain".into()),
            plain_text: Some(trimmed.to_owned()),
            lines: Vec::new(),
            word_synced_lines: Vec::new(),
            romanized_lines: Vec::new(),
            translated_lines: Vec::new(),
            translation_language: None,
        });
    }
    lines.sort_by_key(|line| line.start_ms);
    let plain = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Some(SongLyrics {
        source: Some("local_lrc".into()),
        plain_text: Some(plain),
        lines,
        word_synced_lines: Vec::new(),
        romanized_lines: Vec::new(),
        translated_lines: Vec::new(),
        translation_language: None,
    })
}

/// Loads a local `.lrc` or `.txt` file as `SongLyrics`.
pub fn load_local_lyrics_file(path: impl AsRef<Path>) -> Result<SongLyrics, String> {
    let bytes = fs::read(path.as_ref()).map_err(|e| format!("no se pudo leer el archivo: {e}"))?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("el archivo de letras es demasiado grande".into());
    }
    let text =
        String::from_utf8(bytes).map_err(|_| "el archivo de letras no es UTF-8".to_owned())?;
    parse_local_lrc(&text).ok_or_else(|| "el archivo de letras está vacío".to_owned())
}

fn parse_lrc_timestamp(tag: &str) -> Option<u64> {
    let (mins_s, rest) = tag.split_once(':')?;
    let mins = mins_s.parse::<u64>().ok()?;
    let (secs_s, frac_s) = rest.split_once('.').unwrap_or((rest, ""));
    let secs = secs_s.parse::<u64>().ok()?;
    let frac_ms = if frac_s.is_empty() {
        0
    } else {
        let padded: String = frac_s.chars().take(3).collect();
        let val = padded.parse::<u64>().ok()?;
        match padded.len() {
            1 => val * 100,
            2 => val * 10,
            _ => val,
        }
    };
    Some(mins * 60_000 + secs * 1_000 + frac_ms)
}

fn encode_gzip<T: Serialize>(value: &T) -> Option<Vec<u8>> {
    let json = serde_json::to_vec(value).ok()?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&json).ok()?;
    encoder.finish().ok()
}

fn decode_gzip<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Option<T> {
    let decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.take(4 * 1024 * 1024).read_to_end(&mut out).ok()?;
    serde_json::from_slice(&out).ok()
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = target.with_extension("gz.tmp");
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    fs::rename(&tmp, target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dirs(tag: &str) -> (PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("paint-core-lyrics-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cache = root.join("cache");
        let custom = root.join("custom");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&custom).unwrap();
        (cache, custom)
    }

    #[test]
    fn round_trips_gzip_cache_ttl_and_preserves_custom_on_clear() {
        let (cache_dir, custom_dir) = temp_dirs("ttl");
        let cache = LyricsDiskCache::with_limits(&cache_dir, &custom_dir, 50_000, 100, 20);
        let sample = parse_local_lrc("[00:12.50]Hola mundo\n[00:15.00]Adiós").unwrap();
        assert_eq!(sample.lines.len(), 2);
        assert_eq!(sample.lines[0].start_ms, 12_500);

        cache.save_at("dQw4w9WgXcQ", Some(&sample), 1_000);
        assert_eq!(
            cache.load_at("dQw4w9WgXcQ", 1_050),
            Some(Some(sample.clone()))
        );
        assert_eq!(cache.load_at("dQw4w9WgXcQ", 1_101), None);

        cache.save_at("abcdefghijk", None, 1_000);
        assert_eq!(cache.load_at("abcdefghijk", 1_010), Some(None));
        assert_eq!(cache.load_at("abcdefghijk", 1_025), None);

        cache.save_custom("dQw4w9WgXcQ", &sample).unwrap();
        cache.clear_cache();
        assert_eq!(cache.load_at("dQw4w9WgXcQ", 1_050), None);
        assert_eq!(cache.load_custom("dQw4w9WgXcQ"), Some(sample));
        assert!(cache.load("../escape").is_none());

        let _ = fs::remove_dir_all(cache_dir.parent().unwrap());
    }
}
