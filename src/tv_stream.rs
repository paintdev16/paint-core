//! Signed-in `TVHTML5` (Cobalt / Samsung) fallback for non-Premium accounts when
//! anonymous `VISIONOS` requests sign-in. Uses QuickJS (`Script::Tv`) to solve `sig`/`n`
//! and honors pre-roll ad delays reported by YouTube (`available_at`).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::jsc::{Script, global_solver, resolve_format_url};
use crate::native_source::{AudioCodec, AudioQuality, NativeSourceError, extract_loudness_db};
use crate::web_music_stream::{SolvedStream, pick_ciphered_format};

const TV_ORIGIN: &str = "https://www.youtube.com";
const TV_VERSION: &str = "5.20260707";

struct TvProfile {
    name: &'static str,
    user_agent: &'static str,
    device: &'static [(&'static str, &'static str)],
}

const PROFILES: [TvProfile; 2] = [
    TvProfile {
        name: "Cobalt",
        user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version",
        device: &[],
    },
    TvProfile {
        name: "Samsung",
        user_agent: "Mozilla/5.0 (SMART-TV; Linux; Tizen 2.4.0) AppleWebKit/538.1 (KHTML, like Gecko) Version/2.4.0 TV Safari/538.1",
        device: &[
            ("deviceMake", "Samsung"),
            ("deviceModel", "UKS9800"),
            ("osName", "Tizen"),
            ("osVersion", "2.4.0"),
        ],
    },
];

/// Resolves an audio stream via `TVHTML5` (Cobalt, then Samsung), waiting only when
/// YouTube reports pre-roll ad delay (`available_at`).
pub(crate) async fn resolve_stream(
    client: &Client,
    auth: &crate::AuthenticatedClient,
    video_id: &str,
    visitor: Option<&str>,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    max_length: usize,
) -> Result<SolvedStream, NativeSourceError> {
    let solver = global_solver();
    let player = solver
        .player(client, Script::Tv)
        .await
        .map_err(|_| NativeSourceError::InvalidPlayerResponse)?;
    let mut last_err = NativeSourceError::Unplayable;

    for profile in &PROFILES {
        let mut client_ctx = json!({
            "clientName": "TVHTML5",
            "clientVersion": TV_VERSION,
            "userAgent": profile.user_agent,
            "hl": "en",
            "gl": "US"
        });
        if let Some(v) = visitor {
            client_ctx["visitorData"] = Value::String(v.to_owned());
        }
        for (k, v) in profile.device {
            client_ctx[*k] = Value::String((*v).to_owned());
        }
        let body = json!({
            "context": {"client": client_ctx},
            "videoId": video_id,
            "playbackContext": {
                "contentPlaybackContext": {
                    "html5Preference": "HTML5_PREF_WANTS",
                    "signatureTimestamp": player.sts
                }
            },
            "contentCheckOk": true,
            "racyCheckOk": true
        });
        let mut req = client
            .post(format!("{TV_ORIGIN}/youtubei/v1/player?prettyPrint=false"))
            .header("User-Agent", profile.user_agent)
            .header("X-YouTube-Client-Name", "7")
            .header("X-YouTube-Client-Version", TV_VERSION);
        if let Some(v) = visitor {
            req = req.header("X-Goog-Visitor-Id", v);
        }
        let req = auth
            .sign_player_request(req, TV_ORIGIN)
            .map_err(|_| NativeSourceError::LoginRequired)?;
        let resp = match tokio::time::timeout(Duration::from_secs(12), req.json(&body).send()).await
        {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => {
                last_err = NativeSourceError::Unplayable;
                continue;
            }
            Err(_) => {
                last_err = NativeSourceError::Timeout("consulta TVHTML5");
                continue;
            }
        };
        auth.rotate_cookies(resp.headers());
        if !resp.status().is_success() {
            last_err = NativeSourceError::Http(resp.status());
            continue;
        }
        let payload: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => {
                last_err = NativeSourceError::InvalidPlayerResponse;
                continue;
            }
        };
        match payload["playabilityStatus"]["status"].as_str() {
            Some("OK") => {}
            Some("LOGIN_REQUIRED") => {
                last_err = NativeSourceError::LoginRequired;
                continue;
            }
            Some(_) => {
                last_err = NativeSourceError::Unplayable;
                continue;
            }
            None => {
                last_err = NativeSourceError::InvalidPlayerResponse;
                continue;
            }
        }
        let formats = payload["streamingData"]["adaptiveFormats"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let Some(format) = pick_ciphered_format(formats, quality, preferred_codec, max_length)
        else {
            last_err = NativeSourceError::NoAac;
            continue;
        };
        let url = match resolve_format_url(&solver, &player, format).await {
            Ok(u) => u,
            Err(err) => {
                crate::android_diag(&format!("TVHTML5 ({}) solve err: {err}", profile.name));
                last_err = NativeSourceError::Unplayable;
                continue;
            }
        };
        let ads_secs = pre_roll_ad_seconds(&payload);
        let available_at = if ads_secs > 0.0 {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            let at = now.ceil() + ads_secs;
            crate::android_diag(&format!(
                "TVHTML5 ({}) vid={video_id} pre-roll={ads_secs:.1}s available_at={at:.0}",
                profile.name
            ));
            if ads_secs > 15.0 {
                // Skip rather than stalling playback on long unskippable ad windows.
                last_err = NativeSourceError::Unplayable;
                continue;
            }
            tokio::time::sleep(Duration::from_secs_f64(ads_secs)).await;
            Some(at)
        } else {
            None
        };
        let itag = format["itag"].as_u64().unwrap_or(0);
        let codec = if matches!(itag, 774 | 251 | 250 | 249) {
            AudioCodec::Opus
        } else {
            AudioCodec::Aac
        };
        let Some(length) = format["contentLength"]
            .as_str()
            .and_then(|s| s.parse::<usize>().ok())
        else {
            last_err = NativeSourceError::NoAac;
            continue;
        };
        if !probe_last_byte(client, &url, profile.user_agent, length).await {
            crate::android_diag(&format!(
                "TVHTML5 ({}) vid={video_id} failed last-byte probe (refused past 1 MiB)",
                profile.name
            ));
            last_err = NativeSourceError::Unplayable;
            continue;
        }
        let bitrate_bps = format["averageBitrate"]
            .as_u64()
            .or_else(|| format["bitrate"].as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let duration = format["approxDurationMs"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| format["approxDurationMs"].as_u64())
            .filter(|&ms| ms > 0)
            .map(Duration::from_millis);
        let loudness_db = extract_loudness_db(&payload, format);
        crate::android_diag(&format!(
            "resolved TVHTML5 ({}) vid={video_id} itag={itag} br={bitrate_bps:?} ads={ads_secs:.1}s",
            profile.name
        ));
        return Ok(SolvedStream {
            url,
            length,
            codec,
            bitrate_bps,
            duration,
            loudness_db,
            available_at,
        });
    }
    Err(last_err)
}

/// Probes the final byte of a `TVHTML5` stream (`aeri/src/tv.rs::opens`) so URLs that
/// refuse reads past 1 MiB are rejected before playback begins. Network blips return `true`
/// so transient timeouts never hide playable streams.
async fn probe_last_byte(client: &Client, url: &Url, user_agent: &str, length: usize) -> bool {
    if length == 0 {
        return false;
    }
    let last = length - 1;
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .get(url.clone())
            .header("User-Agent", user_agent)
            .header(reqwest::header::RANGE, format!("bytes={last}-{last}"))
            .send(),
    )
    .await;
    match resp {
        Ok(Ok(r)) => !matches!(
            r.status(),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ),
        Ok(Err(_)) | Err(_) => true,
    }
}

fn pre_roll_ad_seconds(resp: &Value) -> f64 {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut ads = Vec::new();
    for p in list(&resp["adPlacements"]) {
        let p = &p["adPlacementRenderer"];
        if p["config"]["adPlacementConfig"]["kind"] == "AD_PLACEMENT_KIND_START" {
            ads.push(p["renderer"]["instreamVideoAdRenderer"].clone());
        }
    }
    for s in list(&resp["adSlots"]) {
        let s = &s["adSlotRenderer"];
        if s["adSlotMetadata"]["triggerEvent"] == "SLOT_TRIGGER_EVENT_BEFORE_CONTENT" {
            let shown = &s["fulfillmentContent"]["fulfilledLayout"]
                ["playerBytesAdLayoutRenderer"]["renderingContent"];
            ads.push(shown["instreamVideoAdRenderer"].clone());
            for l in list(&shown["playerBytesSequentialLayoutRenderer"]["sequentialLayouts"]) {
                ads.push(l["playerBytesAdLayoutRenderer"]["renderingContent"]["instreamVideoAdRenderer"].clone());
            }
        }
    }
    ads.iter()
        .filter_map(|ad| {
            if let Some(ms) = ad["skipOffsetMilliseconds"].as_f64() {
                return Some(ms / 1000.0);
            }
            let vars = Url::parse(&format!("http://x/?{}", ad["playerVars"].as_str()?)).ok()?;
            vars.query_pairs()
                .find(|(k, _)| k == "length_seconds")?
                .1
                .parse::<f64>()
                .ok()
        })
        .filter(|s| s.is_finite() && *s > 0.0)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_pre_roll_ad_durations() {
        let resp = json!({
            "adPlacements": [{
                "adPlacementRenderer": {
                    "config": {"adPlacementConfig": {"kind": "AD_PLACEMENT_KIND_START"}},
                    "renderer": {"instreamVideoAdRenderer": {"skipOffsetMilliseconds": 5000.0}}
                }
            }]
        });
        assert_eq!(pre_roll_ad_seconds(&resp), 5.0);
    }
}
