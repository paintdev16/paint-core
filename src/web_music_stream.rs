//! Signed-in YouTube Music `WEB_REMIX` (`WEB_MUSIC`) player fallback for Premium
//! accounts, age-restricted tracks, and Premium 256 kbps formats (`itag 774` / `141`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::jsc::{Script, global_solver, resolve_format_url};
use crate::native_source::{
    AudioCodec, AudioQuality, NativeSourceError, extract_loudness_db, is_original_xtags,
};

const MUSIC_ORIGIN: &str = "https://music.youtube.com";
const WEB_ORIGIN: &str = "https://www.youtube.com";
const WEB_MUSIC_VERSION: &str = "1.20260707.12.00";
const WEB_VERSION: &str = "2.20260708.00.00";
const PREMIUM_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

static PREMIUM_CACHE: Mutex<Vec<(u64, Instant, bool)>> = Mutex::new(Vec::new());

pub(crate) struct SolvedStream {
    pub url: Url,
    pub length: usize,
    pub codec: AudioCodec,
    pub bitrate_bps: Option<u32>,
    pub duration: Option<Duration>,
    pub loudness_db: Option<f32>,
    #[allow(dead_code)]
    pub available_at: Option<f64>,
}

/// Extracts the direct progressive feed URL when YouTube Music serves an
/// externally hosted RSS podcast episode (`isExternallyHostedPodcast == true`).
#[allow(dead_code)]
pub(crate) fn extract_external_podcast_feed(resp: &Value) -> Option<(Url, Option<Duration>)> {
    if resp["videoDetails"]["isExternallyHostedPodcast"] != true {
        return None;
    }
    let fmt = &resp["streamingData"]["formats"][0];
    let raw = fmt["url"].as_str()?;
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let duration = fmt["approxDurationMs"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| fmt["approxDurationMs"].as_u64())
        .or_else(|| {
            resp["videoDetails"]["lengthSeconds"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .map(|s| s * 1000)
        })
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis);
    Some((url, duration))
}

/// Returns whether the signed-in account has YouTube or YouTube Music Premium.
/// Results are cached per unique `AuthenticatedClient` session ID for 30 minutes.
pub(crate) async fn has_premium(client: &Client, auth: &crate::AuthenticatedClient) -> bool {
    let key = auth.session_uid();
    {
        let mut cache = PREMIUM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(_, expires, _)| Instant::now() < *expires);
        if let Some((_, _, is_premium)) = cache.iter().find(|(k, _, _)| *k == key) {
            return *is_premium;
        }
    }
    let started = Instant::now();
    let (yt, ytm) = tokio::join!(
        check_youtube_premium(client, auth),
        check_music_premium(client, auth)
    );
    let is_premium =
        yt.as_ref().copied().unwrap_or(false) || ytm.as_ref().copied().unwrap_or(false);
    crate::android_diag(&format!(
        "has_premium result={is_premium} yt={} ytm={} elapsed={}ms",
        yt.is_ok(),
        ytm.is_ok(),
        started.elapsed().as_millis()
    ));
    if yt.is_ok() || ytm.is_ok() {
        let mut cache = PREMIUM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(k, _, _)| *k != key);
        cache.push((key, Instant::now() + PREMIUM_CACHE_TTL, is_premium));
    }
    is_premium
}

async fn check_youtube_premium(
    client: &Client,
    auth: &crate::AuthenticatedClient,
) -> Result<bool, NativeSourceError> {
    let body = json!({
        "context": {
            "client": {"clientName": "WEB", "clientVersion": WEB_VERSION, "hl": "en", "gl": "US"}
        },
        "browseId": "FEwhat_to_watch"
    });
    let req = client
        .post(format!("{WEB_ORIGIN}/youtubei/v1/browse?prettyPrint=false"))
        .header("X-YouTube-Client-Name", "1")
        .header("X-YouTube-Client-Version", WEB_VERSION);
    let req = auth
        .sign_player_request(req, WEB_ORIGIN)
        .map_err(|_| NativeSourceError::LoginRequired)?;
    let resp = tokio::time::timeout(Duration::from_secs(12), req.json(&body).send())
        .await
        .map_err(|_| NativeSourceError::Timeout("verificación Premium"))?
        .map_err(|_| NativeSourceError::Unplayable)?;
    auth.rotate_cookies(resp.headers());
    if !resp.status().is_success() {
        return Err(NativeSourceError::Http(resp.status()));
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|_| NativeSourceError::InvalidPlayerResponse)?;
    let logo = &json["topbar"]["desktopTopbarRenderer"]["logo"]["topbarLogoRenderer"];
    Ok(logo["iconImage"]["iconType"] == "YOUTUBE_PREMIUM_LOGO"
        || logo["tooltipText"]
            .to_string()
            .to_ascii_lowercase()
            .contains("premium"))
}

async fn check_music_premium(
    client: &Client,
    auth: &crate::AuthenticatedClient,
) -> Result<bool, NativeSourceError> {
    let body = json!({
        "context": {
            "client": {"clientName": "WEB_REMIX", "clientVersion": WEB_MUSIC_VERSION, "hl": "en", "gl": "US"}
        }
    });
    let req = client
        .post(format!(
            "{MUSIC_ORIGIN}/youtubei/v1/account/account_menu?prettyPrint=false"
        ))
        .header("X-YouTube-Client-Name", "67")
        .header("X-YouTube-Client-Version", WEB_MUSIC_VERSION);
    let req = auth
        .sign_player_request(req, MUSIC_ORIGIN)
        .map_err(|_| NativeSourceError::LoginRequired)?;
    let resp = tokio::time::timeout(Duration::from_secs(12), req.json(&body).send())
        .await
        .map_err(|_| NativeSourceError::Timeout("verificación Music Premium"))?
        .map_err(|_| NativeSourceError::Unplayable)?;
    auth.rotate_cookies(resp.headers());
    if !resp.status().is_success() {
        return Err(NativeSourceError::Http(resp.status()));
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|_| NativeSourceError::InvalidPlayerResponse)?;
    music_premium_in_menu(&json).ok_or(NativeSourceError::InvalidPlayerResponse)
}

pub(crate) fn music_premium_in_menu(menu: &Value) -> Option<bool> {
    fn collect<'a>(v: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
        match v {
            Value::Object(map) => {
                for (k, val) in map {
                    if k == key {
                        out.push(val);
                    }
                    collect(val, key, out);
                }
            }
            Value::Array(arr) => arr.iter().for_each(|val| collect(val, key, out)),
            _ => {}
        }
    }
    let find = |key: &str| {
        let mut out = Vec::new();
        collect(menu, key, &mut out);
        out
    };
    if find("multiPageMenuRenderer").is_empty() {
        return None;
    }
    if find("activeAccountHeaderRenderer").is_empty() {
        return Some(false);
    }
    let links = find("compactLinkRenderer");
    let has_icon = |icon: &str| links.iter().any(|l| l["icon"]["iconType"] == icon);
    let browse = find("browseEndpoint");
    let has_page = |id: &str, path: &str| {
        browse.iter().any(|b| {
            b["browseId"] == id
                || b["canonicalBaseUrl"]
                    .as_str()
                    .is_some_and(|u| u.starts_with(path))
        }) || find("url")
            .iter()
            .any(|u| u.as_str().is_some_and(|u| u.contains(path)))
    };
    let upgrade = has_icon("UNLIMITED") || has_page("SPunlimited", "/music_premium");
    let member = has_icon("MONETIZATION_ON") || has_page("SPmemberships", "/paid_memberships");
    Some(!upgrade && member)
}

/// Resolves an audio stream through the signed-in `WEB_REMIX` client, solving `sig`/`n`
/// challenges with QuickJS (`Script::Web`).
pub(crate) async fn resolve_stream(
    client: &Client,
    auth: &crate::AuthenticatedClient,
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    max_length: usize,
) -> Result<SolvedStream, NativeSourceError> {
    let started = Instant::now();
    let solver = global_solver();
    let player = solver.player(client, Script::Web).await.map_err(|err| {
        crate::android_diag(&format!(
            "WEB_REMIX vid={video_id} Script::Web prepare failed: {}",
            crate::native_source::sanitize_diag(&err.to_string())
        ));
        NativeSourceError::InvalidPlayerResponse
    })?;
    let body = json!({
        "context": {
            "client": {"clientName": "WEB_REMIX", "clientVersion": WEB_MUSIC_VERSION, "hl": "en", "gl": "US"}
        },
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
    let req = client
        .post(format!(
            "{MUSIC_ORIGIN}/youtubei/v1/player?prettyPrint=false"
        ))
        .header("X-YouTube-Client-Name", "67")
        .header("X-YouTube-Client-Version", WEB_MUSIC_VERSION);
    let req = auth
        .sign_player_request(req, MUSIC_ORIGIN)
        .map_err(|_| NativeSourceError::LoginRequired)?;
    let resp = tokio::time::timeout(Duration::from_secs(12), req.json(&body).send())
        .await
        .map_err(|_| NativeSourceError::Timeout("consulta WEB_REMIX"))?
        .map_err(|_| NativeSourceError::Unplayable)?;
    auth.rotate_cookies(resp.headers());
    if !resp.status().is_success() {
        crate::android_diag(&format!(
            "WEB_REMIX vid={video_id} http={} elapsed={}ms",
            resp.status().as_u16(),
            started.elapsed().as_millis()
        ));
        return Err(NativeSourceError::Http(resp.status()));
    }
    let ip = crate::native_source::ip_family(resp.remote_addr());
    let payload: Value = resp
        .json()
        .await
        .map_err(|_| NativeSourceError::InvalidPlayerResponse)?;
    match payload["playabilityStatus"]["status"].as_str() {
        Some("OK") => {}
        Some("LOGIN_REQUIRED") => {
            let reason = payload["playabilityStatus"]["reason"]
                .as_str()
                .unwrap_or("");
            crate::android_diag(&format!(
                "WEB_REMIX vid={video_id} status=LOGIN_REQUIRED reason=\"{}\" ip={ip} elapsed={}ms",
                crate::native_source::sanitize_diag(reason),
                started.elapsed().as_millis()
            ));
            return Err(NativeSourceError::LoginRequired);
        }
        Some(other) => {
            let reason = payload["playabilityStatus"]["reason"]
                .as_str()
                .unwrap_or("");
            crate::android_diag(&format!(
                "WEB_REMIX vid={video_id} status={other} reason=\"{}\" ip={ip} elapsed={}ms",
                crate::native_source::sanitize_diag(reason),
                started.elapsed().as_millis()
            ));
            return Err(NativeSourceError::Unplayable);
        }
        None => return Err(NativeSourceError::InvalidPlayerResponse),
    }
    let formats = payload["streamingData"]["adaptiveFormats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let format = pick_ciphered_format(formats, quality, preferred_codec, max_length)
        .ok_or(NativeSourceError::NoAac)?;
    let url = resolve_format_url(&solver, &player, format)
        .await
        .map_err(|_| NativeSourceError::Unplayable)?;
    let itag = format["itag"].as_u64().unwrap_or(0);
    let codec = if matches!(itag, 774 | 251 | 250 | 249) {
        AudioCodec::Opus
    } else {
        AudioCodec::Aac
    };
    let length = format["contentLength"]
        .as_str()
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or(NativeSourceError::NoAac)?;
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
        "resolved WEB_MUSIC vid={video_id} itag={itag} br={bitrate_bps:?} loud={loudness_db:?}"
    ));
    Ok(SolvedStream {
        url,
        length,
        codec,
        bitrate_bps,
        duration,
        loudness_db,
        available_at: None,
    })
}

/// Selects the best non-DRM audio format (including ciphered and Premium itags `774`/`141`),
/// preferring `acont=original`.
pub(crate) fn pick_ciphered_format<'a>(
    formats: &'a [Value],
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    max_length: usize,
) -> Option<&'a Value> {
    let itags: &[u64] = match preferred_codec {
        Some(AudioCodec::Aac) => match quality {
            AudioQuality::Low => &[139, 140, 141],
            AudioQuality::Medium => &[140, 139, 141],
            AudioQuality::High | AudioQuality::Best => &[141, 140, 139],
        },
        Some(AudioCodec::Opus) => match quality {
            AudioQuality::Low => &[249, 250, 251, 774, 140, 139],
            AudioQuality::Medium => &[250, 251, 774, 140, 139],
            AudioQuality::High | AudioQuality::Best => &[774, 251, 141, 140, 139],
        },
        None => match quality {
            AudioQuality::Low => &[139, 249, 140, 250],
            AudioQuality::Medium => &[140, 250, 251, 139],
            AudioQuality::High | AudioQuality::Best => &[774, 141, 251, 140, 139],
        },
    };
    let playable = |f: &&Value| -> bool {
        f["drmFamilies"].is_null()
            && (f["url"].is_string() || f["signatureCipher"].is_string())
            && f["contentLength"]
                .as_str()
                .and_then(|s| s.parse::<usize>().ok())
                .is_some_and(|len| len > 0 && len <= max_length)
    };
    itags.iter().find_map(|itag| {
        let same = || {
            formats
                .iter()
                .filter(|f| f["itag"].as_u64() == Some(*itag))
                .filter(playable)
        };
        same()
            .find(|f| f["xtags"].as_str().is_some_and(is_original_xtags))
            .or_else(|| same().find(|f| f["audioTrack"]["audioIsDefault"] == true))
            .or_else(|| same().next())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_music_premium_menu_entries() {
        let build = |icon: &str, id: &str| {
            json!({
                "actions": [{
                    "openPopupAction": {
                        "popup": {
                            "multiPageMenuRenderer": {
                                "header": {"activeAccountHeaderRenderer": {}},
                                "sections": [{
                                    "multiPageMenuSectionRenderer": {
                                        "items": [{
                                            "compactLinkRenderer": {
                                                "icon": {"iconType": icon},
                                                "navigationEndpoint": {
                                                    "browseEndpoint": {"browseId": id}
                                                }
                                            }
                                        }]
                                    }
                                }]
                            }
                        }
                    }
                }]
            })
        };
        assert_eq!(
            music_premium_in_menu(&build("MONETIZATION_ON", "SPmemberships")),
            Some(true)
        );
        assert_eq!(
            music_premium_in_menu(&build("UNLIMITED", "SPunlimited")),
            Some(false)
        );
    }

    #[test]
    fn extracts_externally_hosted_podcast_feed_url() {
        let resp = json!({
            "videoDetails": {"isExternallyHostedPodcast": true, "lengthSeconds": "120"},
            "streamingData": {"formats": [{"url": "https://feeds.example/ep1.mp3"}]}
        });
        let (url, dur) = extract_external_podcast_feed(&resp).expect("podcast feed");
        assert_eq!(url.as_str(), "https://feeds.example/ep1.mp3");
        assert_eq!(dur, Some(Duration::from_secs(120)));
    }
}
