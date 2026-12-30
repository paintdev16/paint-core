use reqwest::header::{ORIGIN, REFERER};
use reqwest::{StatusCode, Url};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::json;

use super::{AuthenticatedClient, AuthenticatedError, MUSIC_ORIGIN};
use crate::client::transport_error;
use crate::{Error, is_youtube_video_id};

#[cfg(test)]
mod tests;

const TRACKING_HOST: &str = "s.youtube.com";
const TRACKING_PATH: &str = "/api/stats/playback";
const WATCHTIME_PATH: &str = "/api/stats/watchtime";
const NONCE_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// One started play's listening-time tracking metadata and schedule.
#[derive(Clone, Debug)]
pub struct PlayTrackingSession {
    video_id: String,
    watchtime_url: Option<String>,
    cpn: String,
    /// Seconds after start for the initial watchtime pings (typically 10, 20, 30).
    pub flush_at: Vec<u64>,
    /// Seconds between subsequent watchtime pings (typically 40).
    pub flush_every: u64,
}

impl AuthenticatedClient {
    /// Reports playback start to YouTube Music using the signed-in account and returns
    /// the session metadata for periodic `watchtime` pings (matching the web player).
    ///
    /// Pass `sts` (`signatureTimestamp`) from the active web player script when available,
    /// otherwise YouTube may omit `playbackTracking`.
    pub async fn report_play_start(
        &self,
        video_id: &str,
        sts: Option<u32>,
    ) -> Result<PlayTrackingSession, AuthenticatedError> {
        if !is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        let mut body = json!({
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        if let Some(sts) = sts {
            body["playbackContext"] = json!({
                "contentPlaybackContext": { "signatureTimestamp": sts }
            });
        }
        let player = self.post("/youtubei/v1/player", body).await?;
        let tracking = &player["playbackTracking"];
        let target = tracking["videostatsPlaybackUrl"]["baseUrl"]
            .as_str()
            .ok_or(Error::Compatibility)?;
        let mut url = validate_tracking_target(target, video_id, TRACKING_PATH)?;
        let cpn = random_tracking_nonce()?;
        set_tracking_query(&mut url, &cpn, &[]);
        self.send_tracking_ping(url, TRACKING_PATH).await?;

        let watchtime_url = tracking["videostatsWatchtimeUrl"]["baseUrl"]
            .as_str()
            .filter(|raw| validate_tracking_target(raw, video_id, WATCHTIME_PATH).is_ok())
            .map(str::to_owned);
        let flush_at = tracking["videostatsScheduledFlushWalltimeSeconds"]
            .as_array()
            .map(|items| items.iter().filter_map(serde_json::Value::as_u64).collect())
            .unwrap_or_default();
        let flush_every = tracking["videostatsDefaultFlushIntervalSeconds"]
            .as_u64()
            .filter(|&s| s > 0)
            .unwrap_or(40);
        Ok(PlayTrackingSession {
            video_id: video_id.to_owned(),
            watchtime_url,
            cpn,
            flush_at,
            flush_every,
        })
    }

    /// Reports the listened stretch `from_seconds..to_seconds` for a play started via
    /// [`AuthenticatedClient::report_play_start`]. Pass `is_final = true` on track end/exit.
    pub async fn report_watchtime(
        &self,
        session: &PlayTrackingSession,
        from_seconds: f64,
        to_seconds: f64,
        elapsed_seconds: f64,
        is_final: bool,
    ) -> Result<(), AuthenticatedError> {
        let Some(target) = session.watchtime_url.as_deref() else {
            return Ok(());
        };
        let mut url = validate_tracking_target(target, &session.video_id, WATCHTIME_PATH)?;
        let st = format!("{from_seconds:.3}");
        let et = format!("{to_seconds:.3}");
        let rt = format!("{elapsed_seconds:.3}");
        let state = if is_final { "paused" } else { "playing" };
        let mut extra = vec![
            ("cmt", et.as_str()),
            ("st", st.as_str()),
            ("et", et.as_str()),
            ("rt", rt.as_str()),
            ("state", state),
        ];
        if is_final {
            extra.push(("final", "1"));
        }
        set_watchtime_query(&mut url, &session.cpn, &extra);
        self.send_tracking_ping(url, WATCHTIME_PATH).await
    }

    /// Reports a completed playback to YouTube Music using the active account.
    ///
    /// Call once after a real playback completes. The player response must supply
    /// a playback-tracking URL for this video. Success means the tracking endpoint
    /// accepted the request with HTTP 204. YouTube controls when and whether the
    /// play appears in the account's visible history.
    pub async fn record_completed_playback(
        &self,
        video_id: &str,
    ) -> Result<(), AuthenticatedError> {
        if !is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        let player = self
            .post("/youtubei/v1/player", json!({"videoId": video_id}))
            .await?;
        let target = player
            .pointer("/playbackTracking/videostatsPlaybackUrl/baseUrl")
            .and_then(serde_json::Value::as_str)
            .ok_or(Error::Compatibility)?;
        let url = playback_tracking_url(target, video_id)?;

        self.send_tracking_ping(url, TRACKING_PATH).await
    }

    /// Reports a podcast episode's listened interval to the account's history.
    ///
    /// The player endpoint must identify the content as a podcast episode. `start`
    /// and `end` are positions in seconds from the same real playback session.
    pub async fn record_podcast_progress(
        &self,
        video_id: &str,
        start_seconds: u32,
        end_seconds: u32,
    ) -> Result<(), AuthenticatedError> {
        if !is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        if start_seconds >= end_seconds {
            return Err(Error::InvalidConfig("el intervalo de escucha no es válido").into());
        }
        let player = self
            .post("/youtubei/v1/player", json!({"videoId": video_id}))
            .await?;
        if player
            .pointer("/videoDetails/videoType")
            .and_then(serde_json::Value::as_str)
            != Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE")
        {
            return Err(Error::Compatibility.into());
        }
        let duration = player
            .pointer("/videoDetails/lengthSeconds")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|duration| *duration > 0)
            .ok_or(Error::Compatibility)?;
        if end_seconds > duration {
            return Err(
                Error::InvalidConfig("el intervalo supera la duración del episodio").into(),
            );
        }
        let target = player
            .pointer("/playbackTracking/videostatsWatchtimeUrl/baseUrl")
            .and_then(serde_json::Value::as_str)
            .ok_or(Error::Compatibility)?;
        let url = watchtime_tracking_url(target, video_id, start_seconds, end_seconds, duration)?;
        self.send_tracking_ping(url, WATCHTIME_PATH).await
    }

    async fn send_tracking_ping(&self, url: Url, _path: &str) -> Result<(), AuthenticatedError> {
        // Wire tests consume the same verified query through a loopback listener.
        #[cfg(test)]
        let url = if self.client.base_url.scheme() == "http" {
            let mut loopback = self.client.base_url.clone();
            loopback.set_path(_path);
            loopback.set_query(url.query());
            loopback
        } else {
            url
        };
        let mut request = self
            .client
            .http
            .get(url)
            .header(ORIGIN, MUSIC_ORIGIN)
            .header(REFERER, MUSIC_ORIGIN);
        if let Some(visitor) = &self.client.context.visitor_data {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        let response = self.authenticate_request(request)?.send().await;
        self.session.validate()?;
        let status = response
            .map_err(transport_error)
            .map_err(Error::from)?
            .status();
        match status {
            StatusCode::NO_CONTENT => Ok(()),
            StatusCode::TOO_MANY_REQUESTS => Err(Error::RateLimited.into()),
            _ if status.is_success() => Err(Error::Compatibility.into()),
            _ => Err(Error::HttpStatus(status.as_u16()).into()),
        }
    }
}

fn playback_tracking_url(target: &str, video_id: &str) -> Result<Url, Error> {
    let mut url = validate_tracking_target(target, video_id, TRACKING_PATH)?;
    append_tracking_nonce(&mut url)?;
    Ok(url)
}

fn watchtime_tracking_url(
    target: &str,
    video_id: &str,
    start_seconds: u32,
    end_seconds: u32,
    duration_seconds: u32,
) -> Result<Url, Error> {
    let mut url = validate_tracking_target(target, video_id, WATCHTIME_PATH)?;
    let params: Vec<_> = url
        .query_pairs()
        .into_owned()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "ver" | "c" | "cpn" | "st" | "et" | "cmt" | "final" | "len"
            )
        })
        .collect();
    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Transport)?;
    let nonce: String = bytes
        .iter()
        .map(|byte| char::from(NONCE_ALPHABET[usize::from(*byte & 63)]))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(params)
        .append_pair("ver", "2")
        .append_pair("c", "WEB_REMIX")
        .append_pair("cpn", &nonce)
        .append_pair("st", &start_seconds.to_string())
        .append_pair("et", &end_seconds.to_string())
        .append_pair("cmt", &end_seconds.to_string())
        .append_pair("len", &duration_seconds.to_string());
    if end_seconds >= duration_seconds {
        url.query_pairs_mut().append_pair("final", "1");
    }
    Ok(url)
}

fn validate_tracking_target(target: &str, video_id: &str, path: &str) -> Result<Url, Error> {
    let url = Url::parse(target).map_err(|_| Error::Compatibility)?;
    if url.scheme() != "https"
        || url.host_str() != Some(TRACKING_HOST)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != path
        || url.fragment().is_some()
    {
        return Err(Error::Compatibility);
    }
    let mut doc_ids = url.query_pairs().filter(|(name, _)| name == "docid");
    if !doc_ids.next().is_some_and(|(_, id)| id == video_id) || doc_ids.next().is_some() {
        return Err(Error::Compatibility);
    }

    Ok(url)
}

fn append_tracking_nonce(url: &mut Url) -> Result<(), Error> {
    let nonce = random_tracking_nonce()?;
    set_tracking_query(url, &nonce, &[]);
    Ok(())
}

fn random_tracking_nonce() -> Result<String, Error> {
    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Transport)?;
    Ok(bytes
        .iter()
        .map(|byte| char::from(NONCE_ALPHABET[usize::from(*byte & 63)]))
        .collect())
}

fn set_tracking_query(url: &mut Url, cpn: &str, extra: &[(&str, &str)]) {
    let params: Vec<_> = url
        .query_pairs()
        .into_owned()
        .filter(|(name, _)| !matches!(name.as_str(), "ver" | "c" | "cpn"))
        .collect();
    let mut pairs = url.query_pairs_mut();
    pairs
        .clear()
        .extend_pairs(params)
        .append_pair("ver", "2")
        .append_pair("c", "WEB_REMIX")
        .append_pair("cpn", cpn);
    for (k, v) in extra {
        pairs.append_pair(k, v);
    }
}

fn set_watchtime_query(url: &mut Url, cpn: &str, extra: &[(&str, &str)]) {
    let params: Vec<_> = url
        .query_pairs()
        .into_owned()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "ver" | "c" | "cpn" | "st" | "et" | "cmt" | "rt" | "state" | "final"
            )
        })
        .collect();
    let mut pairs = url.query_pairs_mut();
    pairs
        .clear()
        .extend_pairs(params)
        .append_pair("ver", "2")
        .append_pair("c", "WEB_REMIX")
        .append_pair("cpn", cpn);
    for (k, v) in extra {
        pairs.append_pair(k, v);
    }
}
