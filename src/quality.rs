//! Unified audio stream quality and origin descriptor.
//!
//! Mirrors `grapedjuice/aeri`'s `src/quality.rs`.

use serde::{Deserialize, Serialize};

/// Audio codec reported for a stream or local file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    Opus,
    Aac,
    Mp3,
    Flac,
    Alac,
    Wav,
    Unknown,
}

impl Codec {
    pub fn from_ext(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "opus" | "ogg" | "oga" | "webm" | "weba" => Self::Opus,
            "flac" => Self::Flac,
            "wav" | "wave" => Self::Wav,
            "alac" => Self::Alac,
            "m4a" | "mp4" | "aac" | "m4b" => Self::Aac,
            "mp3" => Self::Mp3,
            _ => Self::Unknown,
        }
    }

    pub fn from_url(url: &str) -> Self {
        let path = url.split(['?', '#']).next().unwrap_or_default();
        let name = path.rsplit('/').next().unwrap_or_default();
        name.rsplit_once('.')
            .map_or(Self::Unknown, |(_, ext)| Self::from_ext(ext))
    }

    pub fn lossless(self) -> bool {
        matches!(self, Self::Flac | Self::Alac | Self::Wav)
    }

    pub fn display_name(self) -> Option<&'static str> {
        match self {
            Self::Opus => Some("Opus"),
            Self::Aac => Some("AAC"),
            Self::Mp3 => Some("MP3"),
            Self::Flac => Some("FLAC"),
            Self::Alac => Some("ALAC"),
            Self::Wav => Some("WAV"),
            Self::Unknown => None,
        }
    }
}

/// Origin of the audio stream being played.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Stream,
    Premium,
    Downloaded { ext: String },
    Podcast,
    Cached { premium: bool },
    Source { name: String },
}

/// Unified quality descriptor combining codec, format ID, bitrate, bit depth, sample rate,
/// and origin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInfo {
    pub codec: Codec,
    pub itag: Option<u32>,
    pub kbps: Option<u32>,
    pub bit_depth: Option<u32>,
    pub sample_rate: Option<u32>,
    pub origin: Origin,
}

/// Computes average bitrate in kbps from byte length and duration, falling back to `fallback_bps`.
pub fn kbps(bytes: u64, duration_ms: u64, fallback_bps: Option<u64>) -> Option<u32> {
    let avg = (bytes > 0 && duration_ms > 0).then(|| (bytes * 8 + duration_ms / 2) / duration_ms);
    avg.or_else(|| fallback_bps.map(|b| (b + 500) / 1000))
        .filter(|&k| k > 0)
        .map(|k| k.min(u32::MAX as u64) as u32)
}

impl StreamInfo {
    pub fn new(codec: Codec, itag: Option<u32>, kbps: Option<u32>, origin: Origin) -> Self {
        Self {
            codec,
            itag,
            kbps: kbps.filter(|&k| k > 0),
            bit_depth: None,
            sample_rate: None,
            origin,
        }
    }

    pub fn with_sample_rate(mut self, sample_rate: Option<u32>) -> Self {
        self.sample_rate = sample_rate.filter(|&r| r > 0);
        self
    }

    pub fn with_bit_depth(mut self, bit_depth: Option<u32>) -> Self {
        self.bit_depth = bit_depth.filter(|&b| b > 0);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_codecs_lossless_flags_and_average_kbps() {
        assert_eq!(
            Codec::from_url("https://cdn.example.com/track.flac?sig=1"),
            Codec::Flac
        );
        assert!(Codec::Flac.lossless());
        assert!(!Codec::Aac.lossless());
        assert_eq!(Codec::from_ext("m4a"), Codec::Aac);
        assert_eq!(kbps(3_200_000, 100_000, None), Some(256));
        assert_eq!(kbps(0, 0, Some(128_400)), Some(128));
        let info = StreamInfo::new(Codec::Aac, Some(140), Some(128), Origin::Stream)
            .with_sample_rate(Some(44_100));
        assert_eq!(info.itag, Some(140));
        assert_eq!(info.sample_rate, Some(44_100));
    }
}
