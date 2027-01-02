use std::time::Duration;

use serde::Deserialize;

use super::Client;
use crate::Track;

const LRCLIB_SEARCH_URL: &str = "https://lrclib.net/api/search";
const MAX_LYRICS_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_DURATION_DIFFERENCE_SECONDS: f64 = 3.0;

/// An individual line of time-synchronized lyrics.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LyricLine {
    /// Start time relative to the track, in milliseconds.
    pub start_ms: u64,
    pub text: String,
}

/// Lyrics returned by LRCLIB or another lyrics provider for a track.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SongLyrics {
    /// Name of the provider that supplied these lyrics (e.g. `"lrclib"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Unsynchronized lyrics, when the provider has them.
    pub plain_text: Option<String>,
    /// Time-synchronized lines, when the provider has them.
    pub lines: Vec<LyricLine>,
    /// Lines with per-word timing data, when LRCLIB supplies a Lyricsfile.
    #[serde(default)]
    pub word_synced_lines: Vec<WordSyncedLine>,
    /// Optional romanized lines aligned with `lines` by `start_ms`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub romanized_lines: Vec<LyricLine>,
    /// Optional translated lines aligned with `lines` by `start_ms`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub translated_lines: Vec<LyricLine>,
    /// BCP-47 language code of `translated_lines`, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation_language: Option<String>,
}

/// A line containing zero or more individually timed words.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WordSyncedLine {
    pub text: String,
    /// Line start time in milliseconds, if supplied.
    pub start_ms: Option<u64>,
    /// Line end time in milliseconds, if supplied.
    pub end_ms: Option<u64>,
    #[serde(default)]
    pub words: Vec<LyricWord>,
}

/// A word and its optional timing from LRCLIB.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LyricWord {
    pub text: String,
    /// Word start time in milliseconds, if supplied.
    pub start_ms: Option<u64>,
    /// Word end time in milliseconds, if supplied.
    pub end_ms: Option<u64>,
}

impl SongLyrics {
    /// Returns `true` when line-synced or word-synced timing data is available.
    pub fn has_synced_lines(&self) -> bool {
        !self.lines.is_empty() || !self.word_synced_lines.is_empty()
    }

    /// Returns a copy with romanized lines attached.
    pub fn with_romanized(&self, romanized_lines: Vec<LyricLine>) -> Self {
        let mut copy = self.clone();
        copy.romanized_lines = romanized_lines;
        copy
    }

    /// Returns a copy with translated lines and target language attached.
    pub fn with_translation(
        &self,
        language: impl Into<String>,
        translated_lines: Vec<LyricLine>,
    ) -> Self {
        let mut copy = self.clone();
        copy.translation_language = Some(language.into());
        copy.translated_lines = translated_lines;
        copy
    }

    /// Returns a copy with all synchronized timestamps shifted by `offset_ms`.
    /// Negative values shift earlier (clamped at 0 ms); positive values shift later.
    pub fn with_offset_ms(&self, offset_ms: i64) -> Self {
        let shift = |ms: u64| -> u64 {
            if offset_ms < 0 {
                ms.saturating_sub(offset_ms.unsigned_abs())
            } else {
                ms.saturating_add(offset_ms as u64)
            }
        };
        let shift_lines = |lines: &[LyricLine]| -> Vec<LyricLine> {
            lines
                .iter()
                .map(|line| LyricLine {
                    start_ms: shift(line.start_ms),
                    text: line.text.clone(),
                })
                .collect()
        };
        Self {
            source: self.source.clone(),
            plain_text: self.plain_text.clone(),
            lines: shift_lines(&self.lines),
            word_synced_lines: self
                .word_synced_lines
                .iter()
                .map(|line| WordSyncedLine {
                    text: line.text.clone(),
                    start_ms: line.start_ms.map(shift),
                    end_ms: line.end_ms.map(shift),
                    words: line
                        .words
                        .iter()
                        .map(|word| LyricWord {
                            text: word.text.clone(),
                            start_ms: word.start_ms.map(shift),
                            end_ms: word.end_ms.map(shift),
                        })
                        .collect(),
                })
                .collect(),
            romanized_lines: shift_lines(&self.romanized_lines),
            translated_lines: shift_lines(&self.translated_lines),
            translation_language: self.translation_language.clone(),
        }
    }

    /// Formats synchronized lines as standard LRC text (`[MM:SS.xx]text`).
    /// Falls back to `plain_text` when no synced lines are present.
    pub fn to_lrc(&self) -> String {
        if self.lines.is_empty() {
            return self.plain_text.clone().unwrap_or_default();
        }
        let mut out = String::new();
        for line in &self.lines {
            let total_seconds = line.start_ms / 1_000;
            let minutes = total_seconds / 60;
            let seconds = total_seconds % 60;
            let centis = (line.start_ms % 1_000) / 10;
            use std::fmt::Write as _;
            let _ = writeln!(out, "[{minutes:02}:{seconds:02}.{centis:02}]{}", line.text);
        }
        out
    }
}

/// Per-track lyric timing offset store (milliseconds), optionally persisted as JSON.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LyricsOffsetStore {
    offsets_ms: std::collections::BTreeMap<String, i64>,
}

impl LyricsOffsetStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, video_id: &str) -> i64 {
        self.offsets_ms.get(video_id).copied().unwrap_or(0)
    }

    pub fn set(&mut self, video_id: impl Into<String>, offset_ms: i64) {
        let key = video_id.into();
        if offset_ms == 0 {
            self.offsets_ms.remove(&key);
        } else {
            self.offsets_ms.insert(key, offset_ms);
        }
    }

    pub fn remove(&mut self, video_id: &str) -> Option<i64> {
        self.offsets_ms.remove(video_id)
    }

    pub fn load_from_file(path: impl AsRef<std::path::Path>) -> std::io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save_to_file(&self, path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
        let path = path.as_ref();
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(tmp, path)
    }
}

/// Errors that can occur while looking up lyrics.
#[derive(Debug, thiserror::Error)]
pub enum LyricsError {
    #[error("se agotó el tiempo de espera al buscar las letras")]
    Timeout,
    #[error("falló la conexión con LRCLIB")]
    Transport,
    #[error("LRCLIB rechazó la solicitud (HTTP {0})")]
    HttpStatus(u16),
    #[error("la respuesta de LRCLIB supera el límite de 2 MiB")]
    ResponseTooLarge,
    #[error("JSON inválido en la respuesta de LRCLIB")]
    Decode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchResult {
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default)]
    lyricsfile: Option<String>,
}

#[derive(Deserialize)]
struct LyricsFile {
    #[serde(default)]
    plain: Option<String>,
    #[serde(default)]
    lines: Vec<WordSyncedLine>,
}

/// Pluggable async lyrics source used by [`Client::lyrics_with_fallback`].
pub trait LyricsProvider: Send + Sync {
    fn name(&self) -> &str;
    fn fetch<'a>(
        &'a self,
        track: &'a Track,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<SongLyrics>, LyricsError>> + Send + 'a>,
    >;
}

/// Optional async translator for lyric lines.
pub trait LyricsTranslator: Send + Sync {
    fn translate<'a>(
        &'a self,
        lines: &'a [LyricLine],
        target_language: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<LyricLine>, LyricsError>> + Send + 'a>,
    >;
}

/// Optional romanizer/transliterator for lyric lines.
pub trait LyricsRomanizer: Send + Sync {
    fn romanize(&self, lines: &[LyricLine]) -> Vec<LyricLine>;
}

/// Built-in LRCLIB provider adapter for [`lyrics_with_fallback`].
pub struct LrclibLyricsProvider<'a>(pub &'a Client);

impl LyricsProvider for LrclibLyricsProvider<'_> {
    fn name(&self) -> &str {
        "lrclib"
    }

    fn fetch<'a>(
        &'a self,
        track: &'a Track,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<SongLyrics>, LyricsError>> + Send + 'a>,
    > {
        Box::pin(async move { self.0.lyrics(track).await })
    }
}

/// Built-in YouTube Music lyrics provider using InnerTube `next` → `browse`.
pub struct YtMusicLyricsProvider<'a>(pub &'a Client);

impl LyricsProvider for YtMusicLyricsProvider<'_> {
    fn name(&self) -> &str {
        "youtube_music"
    }

    fn fetch<'a>(
        &'a self,
        track: &'a Track,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<SongLyrics>, LyricsError>> + Send + 'a>,
    > {
        Box::pin(async move { self.0.youtube_music_lyrics(&track.video_id).await })
    }
}

const BETTER_LYRICS_URL: &str = "https://lyrics-api.boidu.dev/getLyrics";
const UNISON_LYRICS_URL: &str = "https://unison.betterlyrics.org/lyrics";
const NETEASE_BASE_URL: &str = "https://music.163.com";

static NETEASE_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Enables or disables optional NetEase Cloud Music lyrics queries (enabled by default).
pub fn set_netease_lyrics_enabled(enabled: bool) {
    NETEASE_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub fn netease_lyrics_enabled() -> bool {
    NETEASE_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Built-in Better Lyrics provider for word-by-word karaoke TTML lyrics.
pub struct BetterLyricsProvider<'a>(pub &'a Client);

impl LyricsProvider for BetterLyricsProvider<'_> {
    fn name(&self) -> &str {
        "better_lyrics"
    }

    fn fetch<'a>(
        &'a self,
        track: &'a Track,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<SongLyrics>, LyricsError>> + Send + 'a>,
    > {
        Box::pin(async move { self.0.better_lyrics(track).await })
    }
}

/// Community Unison lyrics provider (`unison.betterlyrics.org`).
pub struct UnisonLyricsProvider<'a>(pub &'a Client);

impl LyricsProvider for UnisonLyricsProvider<'_> {
    fn name(&self) -> &str {
        "unison"
    }

    fn fetch<'a>(
        &'a self,
        track: &'a Track,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<SongLyrics>, LyricsError>> + Send + 'a>,
    > {
        Box::pin(async move { self.0.unison_lyrics(track).await })
    }
}

/// Optional NetEase Cloud Music lyrics provider (enabled by default; toggle via
/// [`set_netease_lyrics_enabled`]).
pub struct NeteaseLyricsProvider<'a>(pub &'a Client);

impl LyricsProvider for NeteaseLyricsProvider<'_> {
    fn name(&self) -> &str {
        "netease"
    }

    fn fetch<'a>(
        &'a self,
        track: &'a Track,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<SongLyrics>, LyricsError>> + Send + 'a>,
    > {
        Box::pin(async move { self.0.netease_lyrics(track).await })
    }
}

/// Proportionally rescales synced timestamps from an original recording's lyrics to match
/// a sped-up or slowed edit (`OriginalRetimed`). Rejects ratios outside `0.5x..=2.0x`.
pub fn retime_lyrics(
    lyrics: &SongLyrics,
    original_duration_secs: u32,
    target_duration_secs: u32,
) -> Option<SongLyrics> {
    if original_duration_secs == 0 || target_duration_secs == 0 {
        return None;
    }
    let ratio = f64::from(target_duration_secs) / f64::from(original_duration_secs);
    if !(0.5..=2.0).contains(&ratio) || !lyrics.has_synced_lines() {
        return None;
    }
    let scale = |ms: u64| ((ms as f64) * ratio).round().max(0.0) as u64;
    let lines = lyrics
        .lines
        .iter()
        .map(|l| LyricLine {
            start_ms: scale(l.start_ms),
            text: l.text.clone(),
        })
        .collect();
    let word_synced_lines = lyrics
        .word_synced_lines
        .iter()
        .map(|wl| WordSyncedLine {
            text: wl.text.clone(),
            start_ms: wl.start_ms.map(scale),
            end_ms: wl.end_ms.map(scale),
            words: wl
                .words
                .iter()
                .map(|w| LyricWord {
                    text: w.text.clone(),
                    start_ms: w.start_ms.map(scale),
                    end_ms: w.end_ms.map(scale),
                })
                .collect(),
        })
        .collect();
    let romanized_lines = lyrics
        .romanized_lines
        .iter()
        .map(|l| LyricLine {
            start_ms: scale(l.start_ms),
            text: l.text.clone(),
        })
        .collect();
    let translated_lines = lyrics
        .translated_lines
        .iter()
        .map(|l| LyricLine {
            start_ms: scale(l.start_ms),
            text: l.text.clone(),
        })
        .collect();
    Some(SongLyrics {
        source: Some("original_retimed".into()),
        plain_text: lyrics.plain_text.clone(),
        lines,
        word_synced_lines,
        romanized_lines,
        translated_lines,
        translation_language: lyrics.translation_language.clone(),
    })
}

/// Fetches lyrics across multiple providers in order, preferring synchronized
/// results and falling back to the first unsynchronized result if no provider
/// returns synced lyrics. Errors from individual providers do not abort the chain
/// unless every provider fails and none produced lyrics.
pub async fn lyrics_with_fallback(
    track: &Track,
    providers: &[&dyn LyricsProvider],
) -> Result<Option<SongLyrics>, LyricsError> {
    let mut plain_fallback: Option<SongLyrics> = None;
    let mut last_error: Option<LyricsError> = None;
    for provider in providers {
        match provider.fetch(track).await {
            Ok(Some(mut lyrics)) => {
                if lyrics.source.is_none() {
                    lyrics.source = Some(provider.name().to_owned());
                }
                if lyrics.has_synced_lines() {
                    return Ok(Some(lyrics));
                }
                if plain_fallback.is_none() {
                    plain_fallback = Some(lyrics);
                }
            }
            Ok(None) => {}
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(fallback) = plain_fallback {
        return Ok(Some(fallback));
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    Ok(None)
}

fn lyrics_sync_rank(lyrics: &SongLyrics) -> u8 {
    if !lyrics.word_synced_lines.is_empty() {
        3
    } else if !lyrics.lines.is_empty() {
        2
    } else if lyrics
        .plain_text
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty())
    {
        1
    } else {
        0
    }
}

fn update_best_lyrics(
    best: &mut Option<SongLyrics>,
    mut candidate: SongLyrics,
    provider_name: &str,
) -> u8 {
    if candidate.source.is_none() {
        candidate.source = Some(provider_name.to_owned());
    }
    let rank = lyrics_sync_rank(&candidate);
    if rank > best.as_ref().map_or(0, lyrics_sync_rank) {
        *best = Some(candidate);
    }
    rank
}

async fn run_tier_parallel(
    track: &Track,
    providers: &[&dyn LyricsProvider],
    best: &mut Option<SongLyrics>,
    last_error: &mut Option<LyricsError>,
) {
    use std::task::{Context, Poll};

    if providers.is_empty() {
        return;
    }
    let mut pending: Vec<_> = providers
        .iter()
        .map(|provider| (provider.name(), Some(provider.fetch(track))))
        .collect();

    std::future::poll_fn(|cx: &mut Context<'_>| {
        let mut any_pending = false;
        for (name, slot) in &mut pending {
            let Some(fut) = slot.as_mut() else {
                continue;
            };
            match fut.as_mut().poll(cx) {
                Poll::Ready(result) => {
                    *slot = None;
                    match result {
                        Ok(Some(lyrics)) => {
                            let rank = update_best_lyrics(best, lyrics, name);
                            // Word-synced karaoke is the highest possible tier; cancel remaining calls immediately.
                            if rank == 3 {
                                return Poll::Ready(());
                            }
                        }
                        Ok(None) => {}
                        Err(error) => *last_error = Some(error),
                    }
                }
                Poll::Pending => any_pending = true,
            }
        }
        if any_pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
}

/// Queries lyrics providers in parallel by tier, preferring the highest sync precision:
/// word-synced karaoke > line-synced > plain text.
///
/// - `tier1` runs concurrently; returns immediately once word-synced lyrics arrive,
///   or right after the tier finishes if any line-synced lyrics were found.
/// - `tier2` runs only if `tier1` produced no synced lyrics; returns immediately once synced.
/// - `tier3` runs only if neither `tier1` nor `tier2` produced synced lyrics.
pub async fn lyrics_best_parallel(
    track: &Track,
    tier1: &[&dyn LyricsProvider],
    tier2: &[&dyn LyricsProvider],
    tier3: &[&dyn LyricsProvider],
) -> Result<Option<SongLyrics>, LyricsError> {
    let mut best: Option<SongLyrics> = None;
    let mut last_error: Option<LyricsError> = None;

    for tier in [tier1, tier2, tier3] {
        if best.as_ref().is_some_and(|l| lyrics_sync_rank(l) >= 2) {
            break;
        }
        run_tier_parallel(track, tier, &mut best, &mut last_error).await;
    }

    if best.is_some() {
        return Ok(best);
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    Ok(None)
}

/// Lightweight built-in romanizer supporting Cyrillic, Japanese Kana (Hiragana/Katakana),
/// and Korean Hangul syllables (Revised Romanization).
/// Consuming apps may supply a richer [`LyricsRomanizer`] for Kanji/Hanzi dictionary lookup.
pub struct BasicRomanizer;

impl LyricsRomanizer for BasicRomanizer {
    fn romanize(&self, lines: &[LyricLine]) -> Vec<LyricLine> {
        lines
            .iter()
            .map(|line| LyricLine {
                start_ms: line.start_ms,
                text: romanize_text(&line.text),
            })
            .collect()
    }
}

fn romanize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
            push_hangul_syllable(&mut out, ch);
        } else if let Some(kana) = romanize_kana(ch) {
            out.push_str(kana);
        } else {
            let mut single = [0_u8; 4];
            let s = ch.encode_utf8(&mut single);
            out.push_str(&romanize_cyrillic(s));
        }
    }
    out
}

fn push_hangul_syllable(out: &mut String, ch: char) {
    const INITIALS: [&str; 19] = [
        "g", "kk", "n", "d", "tt", "r", "m", "b", "pp", "s", "ss", "", "j", "jj", "ch", "k", "t",
        "p", "h",
    ];
    const MEDIALS: [&str; 21] = [
        "a", "ae", "ya", "yae", "eo", "e", "yeo", "ye", "o", "wa", "wae", "oe", "yo", "u", "weo",
        "we", "wi", "yu", "eu", "ui", "i",
    ];
    const FINALS: [&str; 28] = [
        "", "k", "k", "k", "n", "n", "n", "t", "l", "k", "m", "l", "l", "l", "p", "l", "m", "p",
        "p", "t", "t", "ng", "t", "t", "k", "t", "p", "t",
    ];
    let code = (ch as u32) - 0xAC00;
    let initial = (code / 588) as usize;
    let medial = ((code % 588) / 28) as usize;
    let final_jamo = (code % 28) as usize;
    out.push_str(INITIALS[initial]);
    out.push_str(MEDIALS[medial]);
    out.push_str(FINALS[final_jamo]);
}

fn romanize_kana(ch: char) -> Option<&'static str> {
    // Normalize Katakana (U+30A1..=U+30F6) to Hiragana (U+3041..=U+3096).
    let hira = match ch {
        '\u{30A1}'..='\u{30F6}' => char::from_u32(ch as u32 - 0x60)?,
        '\u{3041}'..='\u{3096}' => ch,
        'ー' => return Some("-"),
        _ => return None,
    };
    Some(match hira {
        'あ' | 'ぁ' => "a",
        'い' | 'ぃ' => "i",
        'う' | 'ぅ' => "u",
        'え' | 'ぇ' => "e",
        'お' | 'ぉ' => "o",
        'か' => "ka",
        'き' => "ki",
        'く' => "ku",
        'け' => "ke",
        'こ' => "ko",
        'が' => "ga",
        'ぎ' => "gi",
        'ぐ' => "gu",
        'げ' => "ge",
        'ご' => "go",
        'さ' => "sa",
        'し' => "shi",
        'す' => "su",
        'せ' => "se",
        'そ' => "so",
        'ざ' => "za",
        'じ' => "ji",
        'ず' => "zu",
        'ぜ' => "ze",
        'ぞ' => "zo",
        'た' => "ta",
        'ち' => "chi",
        'つ' => "tsu",
        'て' => "te",
        'と' => "to",
        'だ' => "da",
        'ぢ' => "ji",
        'づ' => "zu",
        'で' => "de",
        'ど' => "do",
        'な' => "na",
        'に' => "ni",
        'ぬ' => "nu",
        'ね' => "ne",
        'の' => "no",
        'は' => "ha",
        'ひ' => "hi",
        'ふ' => "fu",
        'へ' => "he",
        'ほ' => "ho",
        'ば' => "ba",
        'び' => "bi",
        'ぶ' => "bu",
        'べ' => "be",
        'ぼ' => "bo",
        'ぱ' => "pa",
        'ぴ' => "pi",
        'ぷ' => "pu",
        'ぺ' => "pe",
        'ぽ' => "po",
        'ま' => "ma",
        'み' => "mi",
        'む' => "mu",
        'め' => "me",
        'も' => "mo",
        'や' | 'ゃ' => "ya",
        'ゆ' | 'ゅ' => "yu",
        'よ' | 'ょ' => "yo",
        'ら' => "ra",
        'り' => "ri",
        'る' => "ru",
        'れ' => "re",
        'ろ' => "ro",
        'わ' | 'ゎ' => "wa",
        'ゐ' => "wi",
        'ゑ' => "we",
        'を' => "o",
        'ん' => "n",
        'っ' => "",
        _ => return None,
    })
}

fn romanize_cyrillic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let mapped = match ch {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' => "e",
            'ё' => "yo",
            'ж' => "zh",
            'з' => "z",
            'и' => "i",
            'й' => "y",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "kh",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shch",
            'ъ' => "",
            'ы' => "y",
            'ь' => "",
            'э' => "e",
            'ю' => "yu",
            'я' => "ya",
            'А' => "A",
            'Б' => "B",
            'В' => "V",
            'Г' => "G",
            'Д' => "D",
            'Е' => "E",
            'Ё' => "Yo",
            'Ж' => "Zh",
            'З' => "Z",
            'И' => "I",
            'Й' => "Y",
            'К' => "K",
            'Л' => "L",
            'М' => "M",
            'Н' => "N",
            'О' => "O",
            'П' => "P",
            'Р' => "R",
            'С' => "S",
            'Т' => "T",
            'У' => "U",
            'Ф' => "F",
            'Х' => "Kh",
            'Ц' => "Ts",
            'Ч' => "Ch",
            'Ш' => "Sh",
            'Щ' => "Shch",
            'Ъ' => "",
            'Ы' => "Y",
            'Ь' => "",
            'Э' => "E",
            'Ю' => "Yu",
            'Я' => "Ya",
            _ => {
                out.push(ch);
                continue;
            }
        };
        out.push_str(mapped);
    }
    out
}

impl Client {
    fn apply_web_remix_headers(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        request = request
            .header(reqwest::header::ORIGIN, super::MUSIC_ORIGIN)
            .header(reqwest::header::REFERER, super::MUSIC_ORIGIN)
            .header("X-YouTube-Client-Name", super::MUSIC_CLIENT_ID)
            .header("X-YouTube-Client-Version", &self.context.client_version);
        if let Some(visitor) = self
            .context
            .visitor_data
            .as_deref()
            .filter(|v| !v.is_empty())
        {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        request
    }

    /// Fetches lyrics directly from YouTube Music's InnerTube `next` → `browse` endpoints.
    pub async fn youtube_music_lyrics(
        &self,
        video_id: &str,
    ) -> Result<Option<SongLyrics>, LyricsError> {
        if !crate::is_youtube_video_id(video_id) {
            return Ok(None);
        }
        let mut next_url = self.base_url.clone();
        next_url.set_path("/youtubei/v1/next");
        next_url.set_query(Some("prettyPrint=false"));
        let next_body = serde_json::json!({
            "videoId": video_id,
            "context": { "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": self.context.client_version,
                "hl": self.context.language,
                "gl": self.context.region,
            }}
        });
        let next_resp = self
            .apply_web_remix_headers(self.http.post(next_url))
            .json(&next_body)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(map_request_error)?;
        if !next_resp.status().is_success() {
            return Err(LyricsError::HttpStatus(next_resp.status().as_u16()));
        }
        let next_json: serde_json::Value =
            next_resp.json().await.map_err(|_| LyricsError::Decode)?;
        let Some(browse_id) = find_lyrics_browse_id(&next_json) else {
            return Ok(None);
        };
        if let Some(timed) = self.fetch_android_music_timed_lyrics(&browse_id).await {
            return Ok(Some(timed));
        }
        let mut browse_url = self.base_url.clone();
        browse_url.set_path("/youtubei/v1/browse");
        browse_url.set_query(Some("prettyPrint=false"));
        let browse_body = serde_json::json!({
            "browseId": browse_id,
            "context": { "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": self.context.client_version,
                "hl": self.context.language,
                "gl": self.context.region,
            }}
        });
        let browse_resp = self
            .apply_web_remix_headers(self.http.post(browse_url))
            .json(&browse_body)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(map_request_error)?;
        if !browse_resp.status().is_success() {
            return Err(LyricsError::HttpStatus(browse_resp.status().as_u16()));
        }
        let browse_json: serde_json::Value =
            browse_resp.json().await.map_err(|_| LyricsError::Decode)?;
        let Some(text) = extract_yt_music_lyrics_text(&browse_json) else {
            return Ok(None);
        };
        Ok(Some(SongLyrics {
            source: Some("youtube_music".to_owned()),
            plain_text: Some(text),
            lines: Vec::new(),
            word_synced_lines: Vec::new(),
            romanized_lines: Vec::new(),
            translated_lines: Vec::new(),
            translation_language: None,
        }))
    }

    async fn fetch_android_music_timed_lyrics(&self, browse_id: &str) -> Option<SongLyrics> {
        const VERSION: &str = "9.50.51";
        const FIELDS: &str = "contents/elementRenderer/newElement/type/componentType/model/timedLyricsModel/lyricsData/timedLyricsData(lyricLine,cueRange)";
        let mut url = self.base_url.clone();
        url.set_path("/youtubei/v1/browse");
        url.set_query(None);
        let body = serde_json::json!({
            "context": {"client": {"clientName": "ANDROID_MUSIC", "clientVersion": VERSION, "hl": "en", "gl": "US"}},
            "browseId": browse_id,
        });
        let resp = match self
            .http
            .post(url)
            .query(&[("prettyPrint", "false"), ("fields", FIELDS)])
            .header(
                reqwest::header::USER_AGENT,
                format!(
                    "com.google.android.apps.youtube.music/{VERSION} (Linux; U; Android 14) gzip"
                ),
            )
            .header("X-YouTube-Client-Name", "21")
            .header("X-YouTube-Client-Version", VERSION)
            .timeout(Duration::from_secs(8))
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                crate::android_diag(&format!(
                    "yt_music timed lyrics transport error timeout={} connect={}",
                    err.is_timeout(),
                    err.is_connect()
                ));
                return None;
            }
        };
        if !resp.status().is_success() {
            crate::android_diag(&format!(
                "yt_music timed lyrics HTTP {}",
                resp.status().as_u16()
            ));
            return None;
        }
        let json: serde_json::Value = match resp.json().await {
            Ok(json) => json,
            Err(_) => {
                crate::android_diag("yt_music timed lyrics invalid JSON");
                return None;
            }
        };
        parse_android_music_timed_lyrics(&json)
    }

    /// Fetches word-by-word karaoke lyrics from Better Lyrics (`lyrics-api.boidu.dev`).
    pub async fn better_lyrics(&self, track: &Track) -> Result<Option<SongLyrics>, LyricsError> {
        let title = track.title.trim();
        let Some(artist) = track.artists.first().map(|a| a.trim()) else {
            return Ok(None);
        };
        if title.is_empty() || artist.is_empty() {
            return Ok(None);
        }
        let mut params = vec![("s", title.to_owned()), ("a", artist.to_owned())];
        if let Some(album) = track
            .album_title
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            params.push(("al", album.to_owned()));
        }
        if let Some(dur) = track.duration_seconds {
            params.push(("d", dur.to_string()));
        }
        let response = self
            .http
            .get(BETTER_LYRICS_URL)
            .query(&params)
            .header(
                reqwest::header::USER_AGENT,
                concat!("paint-core/", env!("CARGO_PKG_VERSION"), " (lyrics lookup)"),
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(map_request_error)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(LyricsError::HttpStatus(response.status().as_u16()));
        }
        let payload: serde_json::Value = response.json().await.map_err(|_| LyricsError::Decode)?;
        let Some(ttml) = payload["ttml"].as_str().filter(|s| !s.trim().is_empty()) else {
            return Ok(None);
        };
        Ok(parse_ttml_lyrics(ttml))
    }

    /// Queries lyrics concurrently across built-in tiers for maximum synced hit rate:
    /// 1. Parallel: Better Lyrics, Unison, LRCLIB (word-synced wins immediately).
    /// 2. Parallel fallback: NetEase Cloud Music (when enabled).
    /// 3. Final fallback: YouTube Music (timed or plain).
    pub async fn lyrics_best(&self, track: &Track) -> Result<Option<SongLyrics>, LyricsError> {
        let better = BetterLyricsProvider(self);
        let unison = UnisonLyricsProvider(self);
        let lrclib = LrclibLyricsProvider(self);
        let netease = NeteaseLyricsProvider(self);
        let ytm = YtMusicLyricsProvider(self);
        lyrics_best_parallel(track, &[&better, &unison, &lrclib], &[&netease], &[&ytm]).await
    }

    /// Looks up lyrics using [`lyrics_with_fallback`] with LRCLIB tried first,
    /// or a custom ordered provider list when supplied.
    pub async fn lyrics_with_fallback(
        &self,
        track: &Track,
        providers: &[&dyn LyricsProvider],
    ) -> Result<Option<SongLyrics>, LyricsError> {
        lyrics_with_fallback(track, providers).await
    }

    /// Queries the public Unison lyrics service for synced or plain lyrics.
    pub async fn unison_lyrics(&self, track: &Track) -> Result<Option<SongLyrics>, LyricsError> {
        let mut params = vec![("s", track.title.clone())];
        if let Some(artist) = track.artists.first().filter(|a| !a.trim().is_empty()) {
            params.push(("a", artist.clone()));
        }
        if let Some(album) = track.album_title.as_ref().filter(|a| !a.trim().is_empty()) {
            params.push(("al", album.clone()));
        }
        if let Some(duration) = track.duration_seconds.filter(|&d| d > 0) {
            params.push(("d", duration.to_string()));
        }
        let resp = self
            .http
            .get(UNISON_LYRICS_URL)
            .query(&params)
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .map_err(map_request_error)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(LyricsError::HttpStatus(resp.status().as_u16()));
        }
        let bytes = read_bounded_lyrics(resp, MAX_LYRICS_RESPONSE_BYTES).await?;
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| LyricsError::Decode)?;
        Ok(parse_unison_json(&json))
    }

    /// Queries NetEase Cloud Music lyrics when opted in via [`set_netease_lyrics_enabled`].
    pub async fn netease_lyrics(&self, track: &Track) -> Result<Option<SongLyrics>, LyricsError> {
        if !netease_lyrics_enabled() {
            return Ok(None);
        }
        let (Some(duration), Some(artist)) = (
            track.duration_seconds.filter(|&d| d > 0),
            track.artists.first().filter(|a| !a.trim().is_empty()),
        ) else {
            return Ok(None);
        };
        let duration_ms = u64::from(duration) * 1000;
        let query = format!("{} {}", track.title, artist);
        let search_resp = self
            .http
            .get(format!("{NETEASE_BASE_URL}/api/cloudsearch/pc"))
            .header(reqwest::header::REFERER, NETEASE_BASE_URL)
            .query(&[("s", query.as_str()), ("type", "1"), ("limit", "10")])
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .map_err(map_request_error)?;
        if !search_resp.status().is_success() {
            return Err(LyricsError::HttpStatus(search_resp.status().as_u16()));
        }
        let search_bytes = read_bounded_lyrics(search_resp, MAX_LYRICS_RESPONSE_BYTES).await?;
        let found: serde_json::Value =
            serde_json::from_slice(&search_bytes).map_err(|_| LyricsError::Decode)?;
        let Some(song_id) = pick_netease_song_id(&found, duration_ms) else {
            return Ok(None);
        };
        let id_str = song_id.to_string();
        let lyrics_resp = self
            .http
            .get(format!("{NETEASE_BASE_URL}/api/song/lyric/v1"))
            .header(reqwest::header::REFERER, NETEASE_BASE_URL)
            .query(&[
                ("id", id_str.as_str()),
                ("lv", "-1"),
                ("tv", "-1"),
                ("rv", "-1"),
            ])
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .map_err(map_request_error)?;
        if !lyrics_resp.status().is_success() {
            return Err(LyricsError::HttpStatus(lyrics_resp.status().as_u16()));
        }
        let lyrics_bytes = read_bounded_lyrics(lyrics_resp, MAX_LYRICS_RESPONSE_BYTES).await?;
        let json: serde_json::Value =
            serde_json::from_slice(&lyrics_bytes).map_err(|_| LyricsError::Decode)?;
        Ok(parse_netease_json(&json))
    }

    /// Looks up lyrics for a track in LRCLIB.
    ///
    /// Results within three seconds of the track duration are considered. Among those,
    /// synchronized lyrics are preferred. Returns None when no suitable lyrics exist.
    pub async fn lyrics(&self, track: &Track) -> Result<Option<SongLyrics>, LyricsError> {
        let title = track.title.trim();
        let Some(artist) = track.artists.first().map(|artist| artist.trim()) else {
            return Ok(None);
        };
        if title.is_empty() || artist.is_empty() {
            return Ok(None);
        }

        let mut response = self
            .http
            .get(LRCLIB_SEARCH_URL)
            .query(&[("track_name", title), ("artist_name", artist)])
            .header(
                reqwest::header::USER_AGENT,
                concat!("paint-core/", env!("CARGO_PKG_VERSION"), " (lyrics lookup)"),
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(map_request_error)?;

        let status = response.status();
        if !status.is_success() {
            return Err(LyricsError::HttpStatus(status.as_u16()));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_LYRICS_RESPONSE_BYTES as u64)
        {
            return Err(LyricsError::ResponseTooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(map_request_error)? {
            if body.len().saturating_add(chunk.len()) > MAX_LYRICS_RESPONSE_BYTES {
                return Err(LyricsError::ResponseTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        let mut results: Vec<SearchResult> =
            serde_json::from_slice(&body).map_err(|_| LyricsError::Decode)?;

        results.retain(|result| !result.instrumental && has_lyrics(result));
        results.retain(|result| {
            track.duration_seconds.is_none_or(|duration| {
                result.duration.is_some_and(|candidate| {
                    (candidate - f64::from(duration)).abs() <= MAX_DURATION_DIFFERENCE_SECONDS
                })
            })
        });
        results.sort_by(|left, right| {
            let left_distance = duration_distance(track, left);
            let right_distance = duration_distance(track, right);
            has_synced(right)
                .cmp(&has_synced(left))
                .then_with(|| left_distance.total_cmp(&right_distance))
        });

        Ok(results.into_iter().next().and_then(to_song_lyrics))
    }
}

fn map_request_error(error: reqwest::Error) -> LyricsError {
    if error.is_timeout() {
        LyricsError::Timeout
    } else {
        LyricsError::Transport
    }
}

fn has_lyrics(result: &SearchResult) -> bool {
    result
        .plain_lyrics
        .as_deref()
        .is_some_and(|lyrics| !lyrics.trim().is_empty())
        || result
            .synced_lyrics
            .as_deref()
            .is_some_and(|lyrics| !lyrics.trim().is_empty())
        || result
            .lyricsfile
            .as_deref()
            .and_then(parse_lyricsfile)
            .is_some_and(|lyrics| {
                lyrics
                    .plain
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty())
                    || lyrics.lines.iter().any(|line| !line.text.trim().is_empty())
            })
}

fn has_synced(result: &SearchResult) -> bool {
    result
        .synced_lyrics
        .as_deref()
        .is_some_and(|lyrics| !lyrics.trim().is_empty())
        || result
            .lyricsfile
            .as_deref()
            .and_then(parse_lyricsfile)
            .is_some_and(|file| {
                file.lines.iter().any(|line| {
                    line.start_ms.is_some()
                        || line.end_ms.is_some()
                        || line
                            .words
                            .iter()
                            .any(|word| word.start_ms.is_some() || word.end_ms.is_some())
                })
            })
}

fn duration_distance(track: &Track, result: &SearchResult) -> f64 {
    match (track.duration_seconds, result.duration) {
        (Some(duration), Some(candidate)) => (candidate - f64::from(duration)).abs(),
        _ => f64::INFINITY,
    }
}

fn to_song_lyrics(result: SearchResult) -> Option<SongLyrics> {
    let lyricsfile = result.lyricsfile.as_deref().and_then(parse_lyricsfile);
    let plain_text = result
        .plain_lyrics
        .map(|lyrics| lyrics.trim().to_owned())
        .filter(|lyrics| !lyrics.is_empty())
        .or_else(|| {
            lyricsfile
                .as_ref()?
                .plain
                .as_deref()
                .map(str::trim)
                .filter(|lyrics| !lyrics.is_empty())
                .map(str::to_owned)
        });
    let lrc_lines = result
        .synced_lyrics
        .as_deref()
        .map(parse_lrc)
        .unwrap_or_default();
    let lyricsfile_lines = lyricsfile.map_or_else(Vec::new, |file| file.lines);
    let word_synced_lines = lyricsfile_lines
        .iter()
        .filter(|line| !line.words.is_empty())
        .cloned()
        .collect();
    let lines = if lrc_lines.is_empty() {
        lyricsfile_lines
            .iter()
            .filter_map(|line| {
                Some(LyricLine {
                    start_ms: line.start_ms?,
                    text: line.text.clone(),
                })
            })
            .collect()
    } else {
        lrc_lines
    };
    if plain_text.is_none() && lines.is_empty() && lyricsfile_lines.is_empty() {
        return None;
    }
    Some(SongLyrics {
        source: Some("lrclib".to_owned()),
        plain_text,
        lines,
        word_synced_lines,
        romanized_lines: Vec::new(),
        translated_lines: Vec::new(),
        translation_language: None,
    })
}

fn find_lyrics_browse_id(value: &serde_json::Value) -> Option<String> {
    let tabs = value.pointer(
        "/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs",
    )?.as_array()?;
    let mut fallback_by_title = None;
    for tab in tabs {
        let Some(renderer) = tab.get("tabRenderer") else {
            continue;
        };
        if renderer.get("unselectable").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let Some(id) = renderer
            .pointer("/endpoint/browseEndpoint/browseId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        if id.starts_with("MPLYt_") {
            return Some(id.to_owned());
        }
        if fallback_by_title.is_none()
            && renderer
                .get("title")
                .and_then(|v| v.as_str())
                .is_some_and(is_lyrics_tab_title)
        {
            fallback_by_title = Some(id.to_owned());
        }
    }
    fallback_by_title
}

fn is_lyrics_tab_title(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    matches!(
        lower.as_str(),
        "lyrics" | "letras" | "letra" | "paroles" | "songtext" | "testo" | "текст"
    )
}

fn parse_android_music_timed_lyrics(value: &serde_json::Value) -> Option<SongLyrics> {
    let entries = value
        .pointer("/contents/elementRenderer/newElement/type/componentType/model/timedLyricsModel/lyricsData/timedLyricsData")?
        .as_array()?;
    let mut lines = Vec::new();
    let mut plain = Vec::new();
    for entry in entries {
        let Some(text) = entry
            .get("lyricLine")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let start_ms = entry
            .pointer("/cueRange/startTimeMilliseconds")
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
        plain.push(text.to_owned());
        if let Some(ms) = start_ms {
            lines.push(LyricLine {
                start_ms: ms,
                text: text.to_owned(),
            });
        }
    }
    if plain.is_empty() {
        return None;
    }
    lines.sort_by_key(|l| l.start_ms);
    Some(SongLyrics {
        source: Some("youtube_music".to_owned()),
        plain_text: Some(plain.join("\n")),
        lines,
        word_synced_lines: Vec::new(),
        romanized_lines: Vec::new(),
        translated_lines: Vec::new(),
        translation_language: None,
    })
}

fn extract_yt_music_lyrics_text(value: &serde_json::Value) -> Option<String> {
    let contents = value
        .pointer("/contents/sectionListRenderer/contents")?
        .as_array()?;
    for item in contents {
        if let Some(text) = description_shelf_text(&item["musicDescriptionShelfRenderer"]) {
            return Some(text);
        }
        if let Some(inner) = item["itemSectionRenderer"]["contents"].as_array() {
            for child in inner {
                if let Some(text) = description_shelf_text(&child["musicDescriptionShelfRenderer"])
                {
                    return Some(text);
                }
            }
        }
    }
    None
}

fn description_shelf_text(shelf: &serde_json::Value) -> Option<String> {
    let runs = shelf.pointer("/description/runs")?.as_array()?;
    let mut text = String::new();
    for run in runs {
        if let Some(part) = run.get("text").and_then(|v| v.as_str()) {
            text.push_str(part);
        }
    }
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_ttml_time_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Some(secs) = trimmed.strip_suffix('s') {
        return secs
            .parse::<f64>()
            .ok()
            .map(|s| (s * 1_000.0).round() as u64);
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [mm, ss] => {
            let m = mm.parse::<f64>().ok()?;
            let s = ss.parse::<f64>().ok()?;
            Some(((m * 60.0 + s) * 1_000.0).round() as u64)
        }
        [hh, mm, ss] => {
            let h = hh.parse::<f64>().ok()?;
            let m = mm.parse::<f64>().ok()?;
            let s = ss.parse::<f64>().ok()?;
            Some(((h * 3_600.0 + m * 60.0 + s) * 1_000.0).round() as u64)
        }
        _ => None,
    }
}

fn parse_ttml_lyrics(ttml: &str) -> Option<SongLyrics> {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    let mut reader = Reader::from_str(ttml);
    let mut buf = Vec::new();
    let mut lines = Vec::new();
    let mut word_synced_lines = Vec::new();
    let mut plain_lines = Vec::new();

    let mut in_p = false;
    let mut p_begin: Option<u64> = None;
    let mut p_end: Option<u64> = None;
    let mut p_text = String::new();
    let mut p_words = Vec::new();

    let mut in_span = false;
    let mut s_begin: Option<u64> = None;
    let mut s_end: Option<u64> = None;
    let mut s_text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = e.name();
                if name.as_ref() == "p" {
                    in_p = true;
                    p_begin = None;
                    p_end = None;
                    p_text.clear();
                    p_words.clear();
                    for attr in e.attributes().flatten() {
                        let key = attr.key.as_ref();
                        if let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) {
                            if key == "begin" {
                                p_begin = parse_ttml_time_ms(&val);
                            } else if key == "end" {
                                p_end = parse_ttml_time_ms(&val);
                            }
                        }
                    }
                } else if name.as_ref() == "span" && in_p {
                    in_span = true;
                    s_begin = None;
                    s_end = None;
                    s_text.clear();
                    for attr in e.attributes().flatten() {
                        let key = attr.key.as_ref();
                        if let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) {
                            if key == "begin" {
                                s_begin = parse_ttml_time_ms(&val);
                            } else if key == "end" {
                                s_end = parse_ttml_time_ms(&val);
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                let text = e.xml_content(quick_xml::XmlVersion::Implicit1_0);
                if in_span {
                    s_text.push_str(&text);
                } else if in_p {
                    p_text.push_str(&text);
                }
            }
            Ok(Event::End(ref e)) => {
                let name = e.name();
                if name.as_ref() == "span" && in_span {
                    in_span = false;
                    let word = s_text.trim();
                    if !word.is_empty() {
                        if !p_text.is_empty() && !p_text.ends_with(' ') {
                            p_text.push(' ');
                        }
                        p_text.push_str(word);
                        p_words.push(LyricWord {
                            text: word.to_owned(),
                            start_ms: s_begin,
                            end_ms: s_end,
                        });
                    }
                } else if name.as_ref() == "p" && in_p {
                    in_p = false;
                    let trimmed = p_text.trim().to_owned();
                    if !trimmed.is_empty() {
                        plain_lines.push(trimmed.clone());
                        if let Some(start_ms) = p_begin {
                            lines.push(LyricLine {
                                start_ms,
                                text: trimmed.clone(),
                            });
                        }
                        if !p_words.is_empty() {
                            word_synced_lines.push(WordSyncedLine {
                                text: trimmed,
                                start_ms: p_begin,
                                end_ms: p_end,
                                words: std::mem::take(&mut p_words),
                            });
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }

    if plain_lines.is_empty() && lines.is_empty() && word_synced_lines.is_empty() {
        return None;
    }
    Some(SongLyrics {
        source: Some("better_lyrics".to_owned()),
        plain_text: (!plain_lines.is_empty()).then(|| plain_lines.join("\n")),
        lines,
        word_synced_lines,
        romanized_lines: Vec::new(),
        translated_lines: Vec::new(),
        translation_language: None,
    })
}

fn parse_lyricsfile(input: &str) -> Option<LyricsFile> {
    serde_yaml_ng::from_str(input).ok()
}

fn parse_lrc(input: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    for raw_line in input.lines() {
        let mut remaining = raw_line.trim();
        let mut timestamps = Vec::new();
        while let Some(after_open) = remaining.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                break;
            };
            let tag = &after_open[..close];
            if let Some(timestamp) = parse_timestamp(tag) {
                timestamps.push(timestamp);
                remaining = &after_open[close + 1..];
            } else {
                break;
            }
        }
        let text = remaining.trim();
        if text.is_empty() {
            continue;
        }
        for start_ms in timestamps {
            lines.push(LyricLine {
                start_ms,
                text: text.to_owned(),
            });
        }
    }
    lines.sort_by_key(|line| line.start_ms);
    lines
}

fn parse_timestamp(tag: &str) -> Option<u64> {
    let (minutes, seconds) = tag.split_once(':')?;
    let minutes = minutes.parse::<u64>().ok()?;
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let seconds = seconds.parse::<u64>().ok()?;
    if seconds >= 60 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let fractional_ms = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()? * 100,
        2 => fraction.parse::<u64>().ok()? * 10,
        _ => fraction[..3].parse::<u64>().ok()?,
    };
    minutes
        .checked_mul(60_000)?
        .checked_add(seconds * 1_000)?
        .checked_add(fractional_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_result(value: serde_json::Value) -> SongLyrics {
        let result: SearchResult = serde_json::from_value(value).expect("valid LRCLIB result");
        to_song_lyrics(result).expect("lyrics are present")
    }

    #[test]
    fn keeps_word_timing_and_leaves_missing_times_empty() {
        let lyrics = parse_result(serde_json::json!({
            "lyricsfile": "version: '1.0'\nlines:\n  - text: 'Hola mundo'\n    words:\n      - text: 'Hola '\n        start_ms: 125\n        end_ms: 400\n      - text: mundo\n        start_ms: 401\n"
        }));

        assert_eq!(lyrics.lines, Vec::<LyricLine>::new());
        assert_eq!(lyrics.word_synced_lines.len(), 1);
        let line = &lyrics.word_synced_lines[0];
        assert_eq!(line.text, "Hola mundo");
        assert_eq!(line.start_ms, None);
        assert_eq!(line.end_ms, None);
        assert_eq!(
            line.words,
            vec![
                LyricWord {
                    text: "Hola ".into(),
                    start_ms: Some(125),
                    end_ms: Some(400),
                },
                LyricWord {
                    text: "mundo".into(),
                    start_ms: Some(401),
                    end_ms: None,
                },
            ]
        );
    }

    #[test]
    fn keeps_existing_line_synced_lrc_format() {
        let lyrics = parse_result(serde_json::json!({
            "plainLyrics": "Hola mundo",
            "syncedLyrics": "[00:01.25]Hola mundo"
        }));

        assert_eq!(lyrics.plain_text.as_deref(), Some("Hola mundo"));
        assert_eq!(
            lyrics.lines,
            vec![LyricLine {
                start_ms: 1_250,
                text: "Hola mundo".into(),
            }]
        );
        assert!(lyrics.word_synced_lines.is_empty());
    }

    #[test]
    fn keeps_existing_plain_text_format() {
        let lyrics = parse_result(serde_json::json!({
            "plainLyrics": "Hola mundo"
        }));

        assert_eq!(lyrics.plain_text.as_deref(), Some("Hola mundo"));
        assert!(lyrics.lines.is_empty());
        assert!(lyrics.word_synced_lines.is_empty());
    }

    #[test]
    fn shifts_lyrics_timestamps_formats_lrc_and_persists_offsets() {
        let lyrics = parse_result(serde_json::json!({
            "plainLyrics": "Uno\nDos",
            "syncedLyrics": "[00:01.00]Uno\n[00:03.50]Dos"
        }));
        let earlier = lyrics.with_offset_ms(-1_500);
        assert_eq!(earlier.lines[0].start_ms, 0);
        assert_eq!(earlier.lines[1].start_ms, 2_000);
        assert_eq!(earlier.to_lrc(), "[00:00.00]Uno\n[00:02.00]Dos\n");

        let later = lyrics.with_offset_ms(500);
        assert_eq!(later.lines[0].start_ms, 1_500);

        let dir = std::env::temp_dir().join(format!(
            "paint-lyrics-offset-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("offsets.json");
        let mut store = LyricsOffsetStore::new();
        store.set("Kr4EQDVETuA", -250);
        store.save_to_file(&file).unwrap();
        let loaded = LyricsOffsetStore::load_from_file(&file).unwrap();
        assert_eq!(loaded.get("Kr4EQDVETuA"), -250);
        assert_eq!(loaded.get("unknown"), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn fallback_prefers_synced_and_supports_romanization_and_translation() {
        struct StubProvider {
            name: &'static str,
            result: fn() -> Result<Option<SongLyrics>, LyricsError>,
        }
        impl LyricsProvider for StubProvider {
            fn name(&self) -> &str {
                self.name
            }
            fn fetch<'a>(
                &'a self,
                _track: &'a Track,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<Option<SongLyrics>, LyricsError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async move { (self.result)() })
            }
        }

        let failing = StubProvider {
            name: "failing",
            result: || Err(LyricsError::Timeout),
        };
        let plain_only = StubProvider {
            name: "plain_src",
            result: || {
                Ok(Some(SongLyrics {
                    source: None,
                    plain_text: Some("Привет мир".into()),
                    lines: Vec::new(),
                    word_synced_lines: Vec::new(),
                    romanized_lines: Vec::new(),
                    translated_lines: Vec::new(),
                    translation_language: None,
                }))
            },
        };
        let synced = StubProvider {
            name: "synced_src",
            result: || {
                Ok(Some(SongLyrics {
                    source: None,
                    plain_text: None,
                    lines: vec![LyricLine {
                        start_ms: 1_000,
                        text: "Привет".into(),
                    }],
                    word_synced_lines: Vec::new(),
                    romanized_lines: Vec::new(),
                    translated_lines: Vec::new(),
                    translation_language: None,
                }))
            },
        };

        let track = Track {
            video_id: "Kr4EQDVETuA".into(),
            title: "Test".into(),
            artists: vec!["Artist".into()],
            album_title: None,
            duration_seconds: Some(180),
            thumbnails: Vec::new(),
            suggestion_details: None,
        };

        let result = lyrics_with_fallback(&track, &[&failing, &plain_only, &synced])
            .await
            .unwrap()
            .expect("should return synced lyrics");
        assert_eq!(result.source.as_deref(), Some("synced_src"));
        assert!(result.has_synced_lines());

        let romanized = BasicRomanizer.romanize(&result.lines);
        let enriched = result.with_romanized(romanized).with_translation(
            "es",
            vec![LyricLine {
                start_ms: 1_000,
                text: "Hola".into(),
            }],
        );
        assert_eq!(enriched.romanized_lines[0].text, "Privet");
        assert_eq!(enriched.translation_language.as_deref(), Some("es"));
        assert_eq!(enriched.translated_lines[0].text, "Hola");

        let shifted = enriched.with_offset_ms(500);
        assert_eq!(shifted.romanized_lines[0].start_ms, 1_500);
        assert_eq!(shifted.translated_lines[0].start_ms, 1_500);

        let fallback_plain = lyrics_with_fallback(&track, &[&failing, &plain_only])
            .await
            .unwrap()
            .expect("should fall back to plain lyrics");
        assert_eq!(fallback_plain.source.as_deref(), Some("plain_src"));
        assert!(!fallback_plain.has_synced_lines());
    }

    #[test]
    fn romanizes_hangul_kana_and_parses_ttml_and_yt_music_lyrics() {
        let lines = vec![
            LyricLine {
                start_ms: 0,
                text: "안녕".into(),
            },
            LyricLine {
                start_ms: 1_000,
                text: "ありがとう".into(),
            },
            LyricLine {
                start_ms: 2_000,
                text: "アリガトウ".into(),
            },
        ];
        let rom = BasicRomanizer.romanize(&lines);
        assert_eq!(rom[0].text, "annyeong");
        assert_eq!(rom[1].text, "arigatou");
        assert_eq!(rom[2].text, "arigatou");

        let ttml = r#"<tt><body><div><p begin="00:01.000" end="00:03.000"><span begin="00:01.000" end="00:01.800">Hello</span><span begin="00:02.000" end="00:02.900">world</span></p></div></body></tt>"#;
        let parsed = parse_ttml_lyrics(ttml).expect("TTML should parse");
        assert_eq!(parsed.source.as_deref(), Some("better_lyrics"));
        assert_eq!(parsed.lines[0].start_ms, 1_000);
        assert_eq!(parsed.lines[0].text, "Hello world");
        assert_eq!(parsed.word_synced_lines[0].words.len(), 2);
        assert_eq!(parsed.word_synced_lines[0].words[1].start_ms, Some(2_000));

        let next_json = serde_json::json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {
                        "watchNextTabbedResultsRenderer": {
                            "tabs": [{
                                "tabRenderer": {
                                    "title": "Lyrics",
                                    "endpoint": { "browseEndpoint": { "browseId": "MPLYt_abc123" } }
                                }
                            }]
                        }
                    }
                }
            }
        });
        assert_eq!(
            find_lyrics_browse_id(&next_json).as_deref(),
            Some("MPLYt_abc123")
        );
        let browse_json = serde_json::json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [{
                        "musicDescriptionShelfRenderer": {
                            "description": { "runs": [{ "text": "Line 1\n" }, { "text": "Line 2" }] }
                        }
                    }]
                }
            }
        });
        assert_eq!(
            extract_yt_music_lyrics_text(&browse_json).as_deref(),
            Some("Line 1\nLine 2")
        );
        let timed_json = serde_json::json!({
            "contents": {
                "elementRenderer": {
                    "newElement": {
                        "type": {
                            "componentType": {
                                "model": {
                                    "timedLyricsModel": {
                                        "lyricsData": {
                                            "timedLyricsData": [
                                                {"lyricLine": "Uno", "cueRange": {"startTimeMilliseconds": "1200"}},
                                                {"lyricLine": "Dos", "cueRange": {"startTimeMilliseconds": 3400}}
                                            ]
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        let timed = parse_android_music_timed_lyrics(&timed_json).expect("timed lyrics");
        assert_eq!(timed.lines.len(), 2);
        assert_eq!(timed.lines[0].start_ms, 1200);
        assert_eq!(timed.lines[1].text, "Dos");
    }

    #[test]
    fn yt_music_lyrics_helpers_handle_non_zero_shelf_unselectable_tab_and_plain_timed_fallback() {
        // Skips unselectable tab and recognizes localized title fallback.
        let next_json = serde_json::json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {
                        "watchNextTabbedResultsRenderer": {
                            "tabs": [
                                {"tabRenderer": {"title": "Lyrics", "unselectable": true, "endpoint": {"browseEndpoint": {"browseId": "MPLYt_disabled"}}}},
                                {"tabRenderer": {"title": "Paroles", "endpoint": {"browseEndpoint": {"browseId": "custom_lyrics_id"}}}}
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            find_lyrics_browse_id(&next_json).as_deref(),
            Some("custom_lyrics_id")
        );

        // Finds musicDescriptionShelfRenderer at non-zero index.
        let browse_idx1 = serde_json::json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [
                        {"musicMessageRenderer": {"text": {"runs": [{"text": "Notice"}]}}},
                        {"musicDescriptionShelfRenderer": {"description": {"runs": [{"text": "Verse 1\n"}, {"text": "Verse 2"}]}}}
                    ]
                }
            }
        });
        assert_eq!(
            extract_yt_music_lyrics_text(&browse_idx1).as_deref(),
            Some("Verse 1\nVerse 2")
        );

        // Finds musicDescriptionShelfRenderer nested inside itemSectionRenderer.
        let browse_nested = serde_json::json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [
                        {"itemSectionRenderer": {"contents": [
                            {"musicDescriptionShelfRenderer": {"description": {"runs": [{"text": "Nested line"}]}}}
                        ]}}
                    ]
                }
            }
        });
        assert_eq!(
            extract_yt_music_lyrics_text(&browse_nested).as_deref(),
            Some("Nested line")
        );

        // Preserves plain_text when timedLyricsData lacks startTimeMilliseconds.
        let untimed_json = serde_json::json!({
            "contents": {
                "elementRenderer": {
                    "newElement": {
                        "type": {
                            "componentType": {
                                "model": {
                                    "timedLyricsModel": {
                                        "lyricsData": {
                                            "timedLyricsData": [
                                                {"lyricLine": "Primera linea"},
                                                {"lyricLine": "Segunda linea"}
                                            ]
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        let plain = parse_android_music_timed_lyrics(&untimed_json).expect("plain fallback");
        assert_eq!(plain.source.as_deref(), Some("youtube_music"));
        assert!(plain.lines.is_empty());
        assert_eq!(
            plain.plain_text.as_deref(),
            Some("Primera linea\nSegunda linea")
        );
    }

    #[tokio::test]
    async fn youtube_music_lyrics_sends_web_remix_headers_on_next_and_browse() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/next"))
            .and(header("origin", super::super::MUSIC_ORIGIN))
            .and(header("referer", super::super::MUSIC_ORIGIN))
            .and(header("x-youtube-client-name", super::super::MUSIC_CLIENT_ID))
            .and(header("x-youtube-client-version", "1.test.version"))
            .and(header("x-goog-visitor-id", "visitor-abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "contents": {
                    "singleColumnMusicWatchNextResultsRenderer": {
                        "tabbedRenderer": {
                            "watchNextTabbedResultsRenderer": {
                                "tabs": [{
                                    "tabRenderer": {
                                        "title": "Letras",
                                        "endpoint": {"browseEndpoint": {"browseId": "MPLYt_hdrtest"}}
                                    }
                                }]
                            }
                        }
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        // ANDROID_MUSIC timed lyrics returns 404 -> falls back to WEB_REMIX /browse.
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/browse"))
            .and(header("x-youtube-client-name", "21"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/youtubei/v1/browse"))
            .and(header("origin", super::super::MUSIC_ORIGIN))
            .and(header("referer", super::super::MUSIC_ORIGIN))
            .and(header("x-youtube-client-name", super::super::MUSIC_CLIENT_ID))
            .and(header("x-youtube-client-version", "1.test.version"))
            .and(header("x-goog-visitor-id", "visitor-abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "contents": {
                    "sectionListRenderer": {
                        "contents": [
                            {"messageRenderer": {"text": {"runs": [{"text": "Skip"}]}}},
                            {"musicDescriptionShelfRenderer": {"description": {"runs": [{"text": "Hola\nMundo"}]}}}
                        ]
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = Client::new(crate::ClientConfig {
            base_url: server.uri(),
            context: crate::ClientContext {
                client_version: "1.test.version".to_owned(),
                language: "es".to_owned(),
                region: "PE".to_owned(),
                visitor_data: Some("visitor-abc".to_owned()),
            },
            timeout: Duration::from_secs(5),
        })
        .unwrap();

        let lyrics = client
            .youtube_music_lyrics("Kr4EQDVETuA")
            .await
            .unwrap()
            .expect("lyrics");
        assert_eq!(lyrics.source.as_deref(), Some("youtube_music"));
        assert_eq!(lyrics.plain_text.as_deref(), Some("Hola\nMundo"));
    }

    #[test]
    fn retimes_synced_lyrics_and_parses_unison_and_netease_payloads() {
        let unison = serde_json::json!({"lrc": "[00:10.00]Linea uno\n[00:20.00]Linea dos"});
        let parsed = parse_unison_json(&unison).expect("unison");
        assert_eq!(parsed.source.as_deref(), Some("unison"));
        assert_eq!(parsed.lines[0].start_ms, 10_000);

        let retimed = retime_lyrics(&parsed, 200, 160).expect("retimed 0.8x");
        assert_eq!(retimed.source.as_deref(), Some("original_retimed"));
        assert_eq!(retimed.lines[0].start_ms, 8_000);
        assert_eq!(retimed.lines[1].start_ms, 16_000);
        assert!(retime_lyrics(&parsed, 200, 50).is_none());

        let netease = serde_json::json!({
            "lrc": {"lyric": "[00:05.00]Hola"},
            "tlyric": {"lyric": "[00:05.00]Hello"},
            "romalrc": {"lyric": "[00:05.00]Ho-la"}
        });
        let ne = parse_netease_json(&netease).expect("netease");
        assert_eq!(ne.source.as_deref(), Some("netease"));
        assert_eq!(ne.translated_lines[0].text, "Hello");
        assert_eq!(ne.romanized_lines[0].text, "Ho-la");

        let netease_search = serde_json::json!({
            "result": {
                "songs": [
                    {"id": 10, "dt": 182_500},
                    {"id": 20, "duration": 180_200},
                    {"id": 30, "dt": 195_000}
                ]
            }
        });
        assert_eq!(pick_netease_song_id(&netease_search, 180_000), Some(20));
        assert_eq!(pick_netease_song_id(&netease_search, 210_000), None);
    }

    #[tokio::test]
    async fn parallel_lookup_prefers_word_synced_and_stops_at_first_synced_tier() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Stub {
            name: &'static str,
            called: Option<std::sync::Arc<AtomicBool>>,
            make: fn() -> Result<Option<SongLyrics>, LyricsError>,
        }
        impl LyricsProvider for Stub {
            fn name(&self) -> &str {
                self.name
            }
            fn fetch<'a>(
                &'a self,
                _track: &'a Track,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<Option<SongLyrics>, LyricsError>>
                        + Send
                        + 'a,
                >,
            > {
                if let Some(flag) = &self.called {
                    flag.store(true, Ordering::SeqCst);
                }
                Box::pin(async move { (self.make)() })
            }
        }

        let track = Track {
            video_id: "Kr4EQDVETuA".into(),
            title: "Test".into(),
            artists: vec!["Artist".into()],
            album_title: None,
            duration_seconds: Some(180),
            thumbnails: Vec::new(),
            suggestion_details: None,
        };

        let line_synced = Stub {
            name: "lrclib",
            called: None,
            make: || {
                Ok(Some(SongLyrics {
                    source: None,
                    plain_text: None,
                    lines: vec![LyricLine {
                        start_ms: 1_000,
                        text: "Uno".into(),
                    }],
                    word_synced_lines: Vec::new(),
                    romanized_lines: Vec::new(),
                    translated_lines: Vec::new(),
                    translation_language: None,
                }))
            },
        };
        let word_synced = Stub {
            name: "better_lyrics",
            called: None,
            make: || {
                Ok(Some(SongLyrics {
                    source: None,
                    plain_text: None,
                    lines: vec![LyricLine {
                        start_ms: 1_000,
                        text: "Uno".into(),
                    }],
                    word_synced_lines: vec![WordSyncedLine {
                        text: "Uno".into(),
                        start_ms: Some(1_000),
                        end_ms: Some(2_000),
                        words: vec![LyricWord {
                            text: "Uno".into(),
                            start_ms: Some(1_000),
                            end_ms: Some(2_000),
                        }],
                    }],
                    romanized_lines: Vec::new(),
                    translated_lines: Vec::new(),
                    translation_language: None,
                }))
            },
        };
        let plain = Stub {
            name: "plain_t1",
            called: None,
            make: || {
                Ok(Some(SongLyrics {
                    source: None,
                    plain_text: Some("Texto".into()),
                    lines: Vec::new(),
                    word_synced_lines: Vec::new(),
                    romanized_lines: Vec::new(),
                    translated_lines: Vec::new(),
                    translation_language: None,
                }))
            },
        };
        let failing = Stub {
            name: "failing",
            called: None,
            make: || Err(LyricsError::Timeout),
        };

        // Tier 1 word-synced beats line-synced even when listed second, and skips Tier 2/3.
        let t2_flag = std::sync::Arc::new(AtomicBool::new(false));
        let t3_flag = std::sync::Arc::new(AtomicBool::new(false));
        let t2 = Stub {
            name: "netease",
            called: Some(t2_flag.clone()),
            make: || {
                Ok(Some(SongLyrics {
                    source: None,
                    plain_text: None,
                    lines: vec![LyricLine {
                        start_ms: 500,
                        text: "NetEase".into(),
                    }],
                    word_synced_lines: Vec::new(),
                    romanized_lines: Vec::new(),
                    translated_lines: Vec::new(),
                    translation_language: None,
                }))
            },
        };
        let t3 = Stub {
            name: "youtube_music",
            called: Some(t3_flag.clone()),
            make: || Err(LyricsError::Transport),
        };

        let winner = lyrics_best_parallel(&track, &[&line_synced, &word_synced], &[&t2], &[&t3])
            .await
            .unwrap()
            .expect("should pick word-synced");
        assert_eq!(winner.source.as_deref(), Some("better_lyrics"));
        assert!(!winner.word_synced_lines.is_empty());
        assert!(!t2_flag.load(Ordering::SeqCst));
        assert!(!t3_flag.load(Ordering::SeqCst));

        // When Tier 1 only has plain/error, Tier 2 synced wins and Tier 3 is skipped.
        let from_t2 = lyrics_best_parallel(&track, &[&plain, &failing], &[&t2], &[&t3])
            .await
            .unwrap()
            .expect("should fall back to Tier 2 synced");
        assert_eq!(from_t2.source.as_deref(), Some("netease"));
        assert!(t2_flag.load(Ordering::SeqCst));
        assert!(!t3_flag.load(Ordering::SeqCst));

        // When Tier 2/3 fail or return empty, Tier 1 plain text is preserved.
        let fallback_plain = lyrics_best_parallel(&track, &[&plain], &[&failing], &[&t3])
            .await
            .unwrap()
            .expect("should preserve plain fallback");
        assert_eq!(fallback_plain.source.as_deref(), Some("plain_t1"));
        assert_eq!(fallback_plain.plain_text.as_deref(), Some("Texto"));
    }
}

fn parse_unison_json(json: &serde_json::Value) -> Option<SongLyrics> {
    if let Some(lrc) = json
        .get("lrc")
        .or_else(|| json.get("syncedLyrics"))
        .and_then(serde_json::Value::as_str)
        && let Some(mut parsed) = crate::lyrics_cache::parse_local_lrc(lrc)
    {
        parsed.source = Some("unison".into());
        return Some(parsed);
    }
    if let Some(plain) = json
        .get("plainLyrics")
        .or_else(|| json.get("lyrics"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(SongLyrics {
            source: Some("unison".into()),
            plain_text: Some(plain.to_owned()),
            lines: Vec::new(),
            word_synced_lines: Vec::new(),
            romanized_lines: Vec::new(),
            translated_lines: Vec::new(),
            translation_language: None,
        });
    }
    None
}

fn pick_netease_song_id(found: &serde_json::Value, target_ms: u64) -> Option<u64> {
    let tolerance_ms = (MAX_DURATION_DIFFERENCE_SECONDS * 1000.0) as i64;
    found["result"]["songs"]
        .as_array()?
        .iter()
        .filter_map(|song| {
            let id = song["id"].as_u64()?;
            let dt = song["dt"].as_u64().or_else(|| song["duration"].as_u64())?;
            let diff = (dt as i64 - target_ms as i64).abs();
            (diff <= tolerance_ms).then_some((diff, id))
        })
        .min_by_key(|(diff, _)| *diff)
        .map(|(_, id)| id)
}

fn parse_netease_json(json: &serde_json::Value) -> Option<SongLyrics> {
    let raw_lrc = json["lrc"]["lyric"].as_str()?;
    let mut parsed = crate::lyrics_cache::parse_local_lrc(raw_lrc)?;
    parsed.source = Some("netease".into());
    if let Some(raw_trans) = json["tlyric"]["lyric"].as_str()
        && let Some(trans) = crate::lyrics_cache::parse_local_lrc(raw_trans)
    {
        parsed.translated_lines = trans.lines;
    }
    if let Some(raw_roma) = json["romalrc"]["lyric"].as_str()
        && let Some(roma) = crate::lyrics_cache::parse_local_lrc(raw_roma)
    {
        parsed.romanized_lines = roma.lines;
    }
    Some(parsed)
}

async fn read_bounded_lyrics(
    mut resp: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, LyricsError> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(map_request_error)? {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(LyricsError::ResponseTooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}
