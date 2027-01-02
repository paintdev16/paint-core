//! Signed-in `TVHTML5` (Cobalt / Samsung) fallback for non-Premium accounts when
//! anonymous `VISIONOS` requests sign-in. Uses QuickJS (`Script::Tv`) to solve `sig`/`n`
//! and honors pre-roll ad delays reported by YouTube (`available_at`).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

pub(crate) struct TvFailure {
    pub error: NativeSourceError,
    pub turned_away: bool,
}

/// Matches `grapedjuice/aeri/src/tv.rs::turned_away`: returns `true` only when YouTube
/// turns the TV client itself away (bot check, "please sign in", HTTP 401/403/429, or a
/// fresh media URL refused past 1 MiB), never for song-specific failures.
pub(crate) fn is_tv_turned_away_reason(status: &str, reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    status == "LOGIN_REQUIRED"
        && (lower.contains("not a bot") || lower.starts_with("please sign in"))
}

pub(crate) fn is_tv_turned_away_http(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 403 | 429)
}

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
) -> Result<SolvedStream, TvFailure> {
    let solver = global_solver();
    let player = solver.player(client, Script::Tv).await.map_err(|err| {
        crate::android_diag(&format!(
            "TVHTML5 vid={video_id} Script::Tv prepare failed: {}",
            crate::native_source::sanitize_diag(&err.to_string())
        ));
        TvFailure {
            error: NativeSourceError::InvalidPlayerResponse,
            turned_away: false,
        }
    })?;
    let mut last_err = NativeSourceError::Unplayable;
    let mut last_turned_away = false;

    for profile in &PROFILES {
        let asked_at = Instant::now();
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
            .map_err(|_| TvFailure {
                error: NativeSourceError::LoginRequired,
                turned_away: true,
            })?;
        let resp = match tokio::time::timeout(Duration::from_secs(12), req.json(&body).send()).await
        {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => {
                crate::android_diag(&format!(
                    "TVHTML5 ({}) vid={video_id} transport error asked={}ms",
                    profile.name,
                    asked_at.elapsed().as_millis()
                ));
                last_err = NativeSourceError::Unplayable;
                last_turned_away = false;
                continue;
            }
            Err(_) => {
                crate::android_diag(&format!(
                    "TVHTML5 ({}) vid={video_id} timeout asked={}ms",
                    profile.name,
                    asked_at.elapsed().as_millis()
                ));
                last_err = NativeSourceError::Timeout("consulta TVHTML5");
                last_turned_away = true;
                continue;
            }
        };
        auth.rotate_cookies(resp.headers());
        if !resp.status().is_success() {
            let status = resp.status();
            let ip = crate::native_source::ip_family(resp.remote_addr());
            crate::android_diag(&format!(
                "TVHTML5 ({}) vid={video_id} http={} ip={ip} asked={}ms",
                profile.name,
                status.as_u16(),
                asked_at.elapsed().as_millis()
            ));
            last_err = NativeSourceError::Http(status);
            last_turned_away = is_tv_turned_away_http(status);
            continue;
        }
        let ip = crate::native_source::ip_family(resp.remote_addr());
        let asked_ms = asked_at.elapsed().as_millis();
        let payload: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => {
                crate::android_diag(&format!(
                    "TVHTML5 ({}) vid={video_id} invalid JSON ip={ip} asked={asked_ms}ms",
                    profile.name
                ));
                last_err = NativeSourceError::InvalidPlayerResponse;
                last_turned_away = false;
                continue;
            }
        };
        match payload["playabilityStatus"]["status"].as_str() {
            Some("OK") => {}
            Some("LOGIN_REQUIRED") => {
                let reason = payload["playabilityStatus"]["reason"]
                    .as_str()
                    .unwrap_or("");
                crate::android_diag(&format!(
                    "TVHTML5 ({}) vid={video_id} status=LOGIN_REQUIRED reason=\"{}\" ip={ip} asked={asked_ms}ms",
                    profile.name,
                    crate::native_source::sanitize_diag(reason)
                ));
                last_err = NativeSourceError::LoginRequired;
                last_turned_away = is_tv_turned_away_reason("LOGIN_REQUIRED", reason);
                continue;
            }
            Some(other) => {
                let reason = payload["playabilityStatus"]["reason"]
                    .as_str()
                    .unwrap_or("");
                crate::android_diag(&format!(
                    "TVHTML5 ({}) vid={video_id} status={other} reason=\"{}\" ip={ip} asked={asked_ms}ms",
                    profile.name,
                    crate::native_source::sanitize_diag(reason)
                ));
                last_err = NativeSourceError::Unplayable;
                last_turned_away = false;
                continue;
            }
            None => {
                crate::android_diag(&format!(
                    "TVHTML5 ({}) vid={video_id} missing playabilityStatus ip={ip} asked={asked_ms}ms",
                    profile.name
                ));
                last_err = NativeSourceError::InvalidPlayerResponse;
                last_turned_away = false;
                continue;
            }
        }
        let formats = payload["streamingData"]["adaptiveFormats"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let Some(format) = pick_ciphered_format(formats, quality, preferred_codec, max_length)
        else {
            crate::android_diag(&format!(
                "TVHTML5 ({}) vid={video_id} no playable format (formats={}) ip={ip} asked={asked_ms}ms",
                profile.name,
                formats.len()
            ));
            last_err = NativeSourceError::NoAac;
            last_turned_away = false;
            continue;
        };
        let solve_at = Instant::now();
        let url = match resolve_format_url(&solver, &player, format).await {
            Ok(u) => u,
            Err(err) => {
                crate::android_diag(&format!(
                    "TVHTML5 ({}) vid={video_id} solve err=\"{}\" ip={ip} asked={asked_ms}ms solved={}ms",
                    profile.name,
                    crate::native_source::sanitize_diag(&err.to_string()),
                    solve_at.elapsed().as_millis()
                ));
                last_err = NativeSourceError::Unplayable;
                last_turned_away = false;
                continue;
            }
        };
        let solved_ms = solve_at.elapsed().as_millis();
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
                last_turned_away = false;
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
            last_turned_away = false;
            continue;
        };
        if !probe_last_byte(client, &url, profile.user_agent, length).await {
            crate::android_diag(&format!(
                "TVHTML5 ({}) vid={video_id} failed last-byte probe (refused past 1 MiB) ip={ip}",
                profile.name
            ));
            last_err = NativeSourceError::Http(reqwest::StatusCode::FORBIDDEN);
            last_turned_away = true;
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
            "resolved TVHTML5 ({}) vid={video_id} itag={itag} br={bitrate_bps:?} ip={ip} asked={asked_ms}ms solved={solved_ms}ms ads={ads_secs:.1}s",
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
    Err(TvFailure {
        error: last_err,
        turned_away: last_turned_away,
    })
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
            let shown = &s["fulfillmentContent"]["fulfilledLayout"]["playerBytesAdLayoutRenderer"]
                ["renderingContent"];
            ads.push(shown["instreamVideoAdRenderer"].clone());
            for l in list(&shown["playerBytesSequentialLayoutRenderer"]["sequentialLayouts"]) {
                ads.push(
                    l["playerBytesAdLayoutRenderer"]["renderingContent"]["instreamVideoAdRenderer"]
                        .clone(),
                );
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

    #[test]
    fn classifies_tv_turned_away_like_aeri() {
        assert!(is_tv_turned_away_reason(
            "LOGIN_REQUIRED",
            "Sign in to confirm you're not a bot"
        ));
        assert!(is_tv_turned_away_reason("LOGIN_REQUIRED", "Please sign in"));
        assert!(!is_tv_turned_away_reason(
            "LOGIN_REQUIRED",
            "Sign in to confirm your age"
        ));
        assert!(!is_tv_turned_away_reason("UNPLAYABLE", "Video unavailable"));
        assert!(is_tv_turned_away_http(reqwest::StatusCode::UNAUTHORIZED));
        assert!(is_tv_turned_away_http(reqwest::StatusCode::FORBIDDEN));
        assert!(is_tv_turned_away_http(
            reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(!is_tv_turned_away_http(reqwest::StatusCode::NOT_FOUND));
    }
}
