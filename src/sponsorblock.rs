//! SponsorBlock (`sponsor.ajay.app`) client using SHA-256 hash prefix lookup so the
//! server never sees which video ID is playing.
//!
//! Mirrors `grapedjuice/aeri`'s `src/sponsorblock.rs`: uses `ring::digest::SHA256`
//! (no extra crates) and validates each segment's `videoDuration` against the actual
//! stream duration within ±3 seconds.

use reqwest::{Client, StatusCode, Url};
use ring::digest::{SHA256, digest};
use serde::Deserialize;

const API: &str = "https://sponsor.ajay.app/api/skipSegments";
const CATEGORIES: &str = r#"["music_offtopic","sponsor","selfpromo","interaction"]"#;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const DURATION_TOLERANCE_SECS: f64 = 3.0;

/// One non-music or promotional segment to skip (timestamps in seconds).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkipSegment {
    pub start: f64,
    pub end: f64,
    /// Duration of the upload the segment was submitted for (0 if unknown).
    pub video_duration: f64,
}

impl SkipSegment {
    /// Returns `true` when the segment matches a stream of `duration_secs`.
    pub fn fits(&self, duration_secs: f64) -> bool {
        self.video_duration <= 0.0
            || (self.video_duration - duration_secs).abs() < DURATION_TOLERANCE_SECS
    }
}

#[derive(Deserialize)]
struct ApiVideo {
    #[serde(rename = "videoID")]
    video_id: String,
    segments: Vec<ApiSegment>,
}

#[derive(Deserialize)]
struct ApiSegment {
    segment: [f64; 2],
    #[serde(rename = "actionType")]
    action: String,
    #[serde(rename = "videoDuration", default)]
    duration: f64,
}

/// Computes the 4-hex-character SHA-256 prefix sent to SponsorBlock's k-anonymity API.
pub fn video_id_prefix(video_id: &str) -> String {
    let hash = digest(&SHA256, video_id.as_bytes());
    let bytes = hash.as_ref();
    format!("{:02x}{:02x}", bytes[0], bytes[1])
}

/// Parses and filters a SponsorBlock JSON response for `video_id`.
pub fn parse_segments(json: &[u8], video_id: &str) -> Result<Vec<SkipSegment>, String> {
    let videos: Vec<ApiVideo> = serde_json::from_slice(json)
        .map_err(|e| format!("respuesta SponsorBlock inválida: {e}"))?;
    let mut out: Vec<SkipSegment> = videos
        .into_iter()
        .filter(|v| v.video_id == video_id)
        .flat_map(|v| v.segments)
        .filter(|s| {
            s.action == "skip"
                && s.segment[0].is_finite()
                && s.segment[1].is_finite()
                && s.segment[0] >= 0.0
                && s.segment[1] > s.segment[0] + 0.5
        })
        .map(|s| SkipSegment {
            start: s.segment[0],
            end: s.segment[1],
            video_duration: s.duration,
        })
        .collect();
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    Ok(out)
}

/// Queries SponsorBlock skip segments for `video_id` using its 4-hex SHA-256 prefix.
pub async fn fetch_segments(http: &Client, video_id: &str) -> Result<Vec<SkipSegment>, String> {
    if !crate::is_youtube_video_id(video_id) {
        return Err("video_id inválido".into());
    }
    let prefix = video_id_prefix(video_id);
    let url = Url::parse_with_params(
        &format!("{API}/{prefix}"),
        [("categories", CATEGORIES), ("actionType", "skip")],
    )
    .map_err(|_| "URL SponsorBlock inválida".to_owned())?;
    let mut resp = http
        .get(url)
        .timeout(std::time::Duration::from_secs(6))
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if resp.status() == StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err("respuesta SponsorBlock demasiado grande".into());
        }
        buf.extend_from_slice(&chunk);
    }
    parse_segments(&buf, video_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_exact_video_id_sorts_segments_and_checks_duration() {
        let payload = br#"[
            {"videoID":"other123456","segments":[{"segment":[0.0,10.0],"actionType":"skip","videoDuration":180.0}]},
            {"videoID":"dQw4w9WgXcQ","segments":[
                {"segment":[120.0,130.0],"actionType":"skip","videoDuration":213.0},
                {"segment":[1.0,1.2],"actionType":"skip","videoDuration":213.0},
                {"segment":[0.0,15.0],"actionType":"mute","videoDuration":213.0},
                {"segment":[0.0,8.0],"actionType":"skip","videoDuration":213.0}
            ]}
        ]"#;
        let segs = parse_segments(payload, "dQw4w9WgXcQ").expect("parsed");
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].start, 0.0);
        assert_eq!(segs[0].end, 8.0);
        assert_eq!(segs[1].start, 120.0);
        assert!(segs[0].fits(214.0));
        assert!(!segs[0].fits(230.0));
        assert_eq!(video_id_prefix("dQw4w9WgXcQ").len(), 4);
    }
}
