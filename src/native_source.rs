//! Bounded access to anonymous YouTube Music AAC sources over HTTPS.

use std::future::Future;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{CONTENT_RANGE, ORIGIN, RANGE};
use reqwest::{Client, Response, StatusCode, Url};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::native_range::RangeSource;

const HOME: &str = "https://music.youtube.com/";
const PLAYER: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const PLAYER_ORIGIN: &str = "https://www.youtube.com";
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const CLIENT_VERSION: &str = "1.02";
const IOS_PRODUCER_UA: &str =
    "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
const IOS_PRODUCER_VERSION: &str = "0.147.945";
const METADATA_LIMIT: usize = 4 * 1024 * 1024;
const FULL_LIMIT: usize = 16 * 1024 * 1024;
const STREAM_LIMIT: usize = 512 * 1024 * 1024;
const PREVIEW_LIMIT: usize = 384 * 1024;
const STREAM_RESOLVE_ATTEMPTS: u32 = 3;
const STREAM_RESOLVE_DELAY: Duration = Duration::from_millis(100);
const VISITOR_TTL: Duration = Duration::from_secs(30 * 60);
const NO_VISITOR_TTL: Duration = Duration::from_secs(60);
const VISITOR_TIMEOUT: Duration = Duration::from_secs(3);
const STREAM_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const STREAM_CACHE_MAX_ENTRIES: usize = 64;

static VISITOR: VisitorCache = VisitorCache {
    value: Mutex::const_new(None),
    epoch: std::sync::atomic::AtomicU64::new(0),
};
static STREAM_CACHE: std::sync::Mutex<Vec<CachedStream>> = std::sync::Mutex::new(Vec::new());
/// Enabled once a progressive `VISIONOS` file is refused with HTTP 403 past 1 MiB
/// (YouTube's PO-token cutoff experiment, matching `grapedjuice/aeri`'s `visionos_hls`).
/// Scoped to the current session in memory, matching `grapedjuice/aeri/src/backend.rs`.
static VISIONOS_HLS_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const REFUSAL_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_REFUSAL_ENTRIES: usize = 256;
const TV_REST_AFTER_FAILURES: u32 = 3;
const TV_REST_DURATION: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClientKind {
    IosProducer,
    WebMusic,
    TvHtml5,
}

static REFUSALS: std::sync::Mutex<Vec<(String, ClientKind, Instant)>> =
    std::sync::Mutex::new(Vec::new());

struct TvHealth {
    consecutive_failures: u32,
    resting_from: Option<Instant>,
}

static TV_HEALTH: std::sync::Mutex<TvHealth> = std::sync::Mutex::new(TvHealth {
    consecutive_failures: 0,
    resting_from: None,
});

fn is_client_refused(video_id: &str, kind: ClientKind) -> bool {
    let now = Instant::now();
    let mut map = REFUSALS.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|(_, _, exp)| *exp > now);
    map.iter().any(|(id, k, _)| id == video_id && *k == kind)
}

fn note_client_refusal(video_id: &str, kind: ClientKind) {
    let now = Instant::now();
    let mut map = REFUSALS.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|(id, k, exp)| *exp > now && !(id == video_id && *k == kind));
    if map.len() >= MAX_REFUSAL_ENTRIES {
        map.remove(0);
    }
    map.push((video_id.to_owned(), kind, now + REFUSAL_TTL));
}

fn is_tv_resting() -> bool {
    let health = TV_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    health
        .resting_from
        .is_some_and(|at| Instant::now().saturating_duration_since(at) < TV_REST_DURATION)
}

fn is_transient_network_error(error: &NativeSourceError) -> bool {
    matches!(
        error,
        NativeSourceError::Timeout(_) | NativeSourceError::Transport { .. }
    )
}

pub(crate) fn reset_client_health() {
    REFUSALS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let mut health = TV_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    health.consecutive_failures = 0;
    health.resting_from = None;
}

/// Clears all in-memory playback state tied to the previous session (guest `VISITOR_DATA`,
/// client refusals, `TVHTML5` rest window, and `VISIONOS_HLS_MODE`) so signing out matches
/// a clean process restart without deleting user downloads or settings.
pub(crate) fn reset_session_state() {
    reset_client_health();
    VISIONOS_HLS_MODE.store(false, std::sync::atomic::Ordering::Release);
    VISITOR.clear();
    crate::android_diag("session state cleared (visitor, client health, HLS mode)");
}

/// Mirrors `grapedjuice/aeri/src/tv.rs::Record::worked`: a success started before
/// the rest window began does not end the rest.
fn note_tv_worked(asked: Instant) {
    let mut health = TV_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    if health
        .resting_from
        .is_none_or(|at| asked.saturating_duration_since(at) >= TV_REST_DURATION)
    {
        health.consecutive_failures = 0;
        health.resting_from = None;
    }
}

/// Mirrors `grapedjuice/aeri/src/tv.rs::Record::refused`.
fn note_tv_refused(cut_off: bool, now: Instant) {
    let mut health = TV_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    health.consecutive_failures = if cut_off {
        TV_REST_AFTER_FAILURES
    } else {
        health.consecutive_failures.saturating_add(1)
    };
    if health.consecutive_failures >= TV_REST_AFTER_FAILURES {
        health.resting_from = Some(now);
        crate::android_diag("TVHTML5 resting for 10m after repeated turned-away failures");
    }
}

/// Sanitizes untrusted diagnostic strings before sending them to `PaintCoreDiag`:
/// strips control characters/newlines, redacts any URL, and caps length to 160 chars.
pub(crate) fn sanitize_diag(raw: &str) -> String {
    let without_urls = if raw.contains("http://") || raw.contains("https://") {
        raw.split_whitespace()
            .filter(|token| {
                let lower = token.to_ascii_lowercase();
                !lower.starts_with("http://") && !lower.starts_with("https://")
            })
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        raw.to_owned()
    };
    let mut out = String::with_capacity(without_urls.len().min(160));
    let mut prev_space = true;
    for ch in without_urls.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
        if out.chars().count() >= 160 {
            break;
        }
    }
    out.trim_end().to_owned()
}

pub(crate) fn ip_family(addr: Option<std::net::SocketAddr>) -> &'static str {
    match addr {
        Some(std::net::SocketAddr::V4(_)) => "V4",
        Some(std::net::SocketAddr::V6(_)) => "V6",
        None => "?",
    }
}

pub(crate) fn visionos_hls_enabled() -> bool {
    VISIONOS_HLS_MODE.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn enable_visionos_hls() {
    if !VISIONOS_HLS_MODE.swap(true, std::sync::atomic::Ordering::AcqRel) {
        crate::android_diag("VISIONOS_HLS_MODE enabled for session (bypassing 1 MiB cutoff)");
    }
}

/// Supported streaming audio codecs reported by InnerTube or a custom provider.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    #[default]
    Aac,
    /// Opus in WebM/Matroska (itag 251/250/249) or Ogg.
    Opus,
}

/// Preferred audio quality tier when negotiating a source.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum AudioQuality {
    Low,
    Medium,
    #[default]
    High,
    Best,
}

impl AudioQuality {
    fn target_bitrate(self) -> u32 {
        match self {
            Self::Low => 64_000,
            Self::Medium => 128_000,
            Self::High => 160_000,
            Self::Best => u32::MAX,
        }
    }
}

/// Metadata about a selectable audio format without exposing its direct media URL.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioFormatOption {
    pub codec: AudioCodec,
    pub itag: u32,
    pub bitrate_bps: Option<u32>,
    pub content_length: usize,
}

/// An error resolving or fetching an anonymous AAC source.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NativeSourceError {
    #[error("el identificador de YouTube Music no es válido")]
    InvalidId,
    #[error("no se pudo completar la solicitud durante {stage}")]
    Transport {
        stage: &'static str,
        #[source]
        source: reqwest::Error,
    },
    #[error("se agotó el tiempo de espera durante {0}")]
    Timeout(&'static str),
    #[error("YouTube respondió HTTP {0}")]
    Http(StatusCode),
    #[error("la respuesta de YouTube supera el límite de tamaño")]
    MetadataTooLarge,
    #[error("la respuesta del reproductor de YouTube es inválida")]
    InvalidPlayerResponse,
    #[error("YouTube solicita iniciar sesión para esta pista")]
    LoginRequired,
    #[error("YouTube no autorizó la reproducción anónima de esta pista")]
    Unplayable,
    #[error("YouTube no devolvió una fuente AAC directa válida")]
    NoAac,
    #[error("el códec {0:?} requiere un decodificador o proveedor externo")]
    UnsupportedCodec(AudioCodec),
    #[error("la fuente AAC supera el límite de 16 MiB")]
    AudioTooLarge,
    #[error("YouTube no entregó todos los bytes de audio solicitados")]
    IncompleteAudio,
}

#[derive(Clone)]
struct AacSource {
    url: Url,
    length: usize,
    codec: AudioCodec,
    itag: Option<u32>,
    bitrate_bps: Option<u32>,
    sample_rate: Option<u32>,
    duration: Option<Duration>,
    loudness_db: Option<f32>,
}

struct CachedStream {
    video_id: String,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    scope: StreamScope,
    expires_at: Instant,
    source: AacSource,
}

type StreamScope = Option<(std::sync::Weak<()>, crate::auth::SessionLease)>;

fn stream_scope(
    auth: Option<&crate::AuthenticatedClient>,
) -> Result<StreamScope, NativeSourceError> {
    auth.map(crate::AuthenticatedClient::stream_cache_scope)
        .transpose()
        .map_err(|_| NativeSourceError::LoginRequired)
}

fn same_stream_scope(left: &StreamScope, right: &StreamScope) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some((left, a)), Some((right, b))) => left.ptr_eq(right) && a.matches(b),
        _ => false,
    }
}

impl CachedStream {
    fn valid(&self, now: Instant, wall: SystemTime) -> bool {
        self.expires_at > now
            && self
                .scope
                .as_ref()
                .is_none_or(|(owner, lease)| owner.strong_count() != 0 && lease.validate().is_ok())
            && url_expiration(&self.source.url).is_none_or(|deadline| deadline > wall)
    }
}

fn url_expiration(url: &Url) -> Option<SystemTime> {
    let seconds: u64 = url
        .query_pairs()
        .find(|(key, _)| key == "expire")
        .and_then(|(_, value)| value.parse().ok())
        .or_else(|| {
            let mut segments = url.path_segments()?;
            segments.find(|value| *value == "expire")?;
            segments.next()?.parse().ok()
        })?;
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

async fn get_cached_stream(
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    scope: &StreamScope,
) -> Option<AacSource> {
    let now = Instant::now();
    let wall = SystemTime::now();
    let mut cache = STREAM_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|entry| entry.valid(now, wall));
    cache
        .iter()
        .find(|entry| {
            entry.video_id == video_id
                && entry.quality == quality
                && entry.preferred_codec == preferred_codec
                && same_stream_scope(&entry.scope, scope)
        })
        .map(|entry| entry.source.clone())
}

async fn put_cached_stream(
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    scope: StreamScope,
    source: AacSource,
    reported_lifetime: Option<Duration>,
) {
    let now = Instant::now();
    let wall = SystemTime::now();
    let signed = url_expiration(&source.url);
    if scope.is_some() && signed.is_none() && reported_lifetime.is_none() {
        return;
    }
    let ttl = STREAM_CACHE_TTL
        .min(reported_lifetime.unwrap_or(STREAM_CACHE_TTL))
        .min(signed.map_or(STREAM_CACHE_TTL, |deadline| {
            deadline.duration_since(wall).unwrap_or_default()
        }));
    let ttl = ttl.min(scope.as_ref().map_or(STREAM_CACHE_TTL, |(_, lease)| {
        lease.expires_at().duration_since(wall).unwrap_or_default()
    }));
    if ttl.is_zero() {
        return;
    }
    let mut cache = STREAM_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|entry| {
        entry.valid(now, wall)
            && !(entry.video_id == video_id
                && entry.quality == quality
                && entry.preferred_codec == preferred_codec
                && same_stream_scope(&entry.scope, &scope))
    });
    if cache.len() >= STREAM_CACHE_MAX_ENTRIES {
        cache.remove(0);
    }
    cache.push(CachedStream {
        video_id: video_id.to_owned(),
        quality,
        preferred_codec,
        scope,
        expires_at: now + ttl,
        source,
    });
}

async fn invalidate_cached_stream(video_id: &str, scope: &StreamScope) {
    let mut cache = STREAM_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|entry| entry.video_id != video_id || !same_stream_scope(&entry.scope, scope));
}

/// Drops all cached stream URLs for `video_id` so recovery resolves a fresh URL.
pub(crate) fn invalidate_cached_video(video_id: &str) {
    let mut cache = STREAM_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|entry| entry.video_id != video_id);
}

pub(crate) async fn http_client() -> Result<Client, NativeSourceError> {
    crate::network::shared_client(USER_AGENT).map_err(|error| transport("la inicialización", error))
}

/// Prewarms the shared HTTP client, guest `VISITOR_DATA`, and `Script::Tv` in the background.
pub(crate) fn prewarm() {
    tokio::spawn(async {
        let Ok(client) = http_client().await else {
            return;
        };
        let visitor_fut = VISITOR.get_or_fetch(fetch_visitor_best_effort(&client, HOME));
        let solver = crate::jsc::global_solver();
        let tv_script_fut = solver.player(&client, crate::jsc::Script::Tv);
        let (_, tv_res) = tokio::join!(visitor_fut, tv_script_fut);
        if let Err(err) = tv_res {
            crate::android_diag(&format!(
                "prewarm Script::Tv failed: {}",
                sanitize_diag(&err.to_string())
            ));
        } else {
            crate::android_diag("prewarm Script::Tv ready");
        }
    });
}

struct CachedVisitor {
    epoch: u64,
    expires_at: Instant,
    value: Option<String>,
}

#[derive(Default)]
struct VisitorCache {
    value: Mutex<Option<CachedVisitor>>,
    epoch: std::sync::atomic::AtomicU64,
}

impl VisitorCache {
    fn clear(&self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    async fn get_or_fetch(
        &self,
        fetch: impl Future<Output = Result<Option<String>, NativeSourceError>>,
    ) -> Result<Option<String>, NativeSourceError> {
        // A single refresh runs on a miss. Cancelling it releases the lock for the next caller.
        let mut value = self.value.lock().await;
        let current_epoch = self.epoch.load(std::sync::atomic::Ordering::Acquire);
        if let Some(cached) = value
            .as_ref()
            .filter(|cached| cached.epoch == current_epoch && Instant::now() < cached.expires_at)
        {
            return Ok(cached.value.clone());
        }
        let visitor = fetch.await?;
        let ttl = if visitor.is_some() {
            VISITOR_TTL
        } else {
            NO_VISITOR_TTL
        };
        *value = Some(CachedVisitor {
            epoch: self.epoch.load(std::sync::atomic::Ordering::Acquire),
            expires_at: Instant::now() + ttl,
            value: visitor.clone(),
        });
        Ok(visitor)
    }

    async fn refresh(
        &self,
        fetch: impl Future<Output = Result<Option<String>, NativeSourceError>>,
    ) -> Result<Option<String>, NativeSourceError> {
        let mut value = self.value.lock().await;
        let visitor = fetch.await?;
        let ttl = if visitor.is_some() {
            VISITOR_TTL
        } else {
            NO_VISITOR_TTL
        };
        *value = Some(CachedVisitor {
            epoch: self.epoch.load(std::sync::atomic::Ordering::Acquire),
            expires_at: Instant::now() + ttl,
            value: visitor.clone(),
        });
        Ok(visitor)
    }
}

/// Fetches the AAC source bytes for an eleven-character YouTube Music video ID.
///
/// The complete source is limited to 16 MiB. If `preview` is `true`, only the
/// first 384 KiB are returned, or the entire source if it is smaller. The
/// caller sets the playback duration. Requests are anonymous, do not follow
/// redirects, and keep the visitor ID and direct media URL internal.
///
/// Run this future on a Tokio runtime with I/O and time enabled.
///
/// # Errors
///
/// Returns [`NativeSourceError`] if the ID is invalid, anonymous playback is
/// unavailable, or the response fails its transport, format, or size checks.
pub async fn load_aac(video_id: &str, preview: bool) -> Result<Vec<u8>, NativeSourceError> {
    let (client, source) = resolve_aac(video_id).await?;
    download_aac(&client, source, preview).await
}

#[allow(dead_code)]
pub(crate) async fn stream_aac(video_id: &str) -> Result<RangeSource, NativeSourceError> {
    let (client, source) = resolve_stream_with_retry(|| resolve_aac(video_id)).await?;
    Ok(RangeSource::new(client, source.url, source.length).with_loudness_db(source.loudness_db))
}

pub(crate) async fn stream_with_quality(
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    allow_opus: bool,
) -> Result<(RangeSource, AudioCodec, Option<u32>), NativeSourceError> {
    stream_with_quality_and_auth(video_id, quality, preferred_codec, allow_opus, None).await
}

pub(crate) async fn stream_with_quality_and_auth(
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    allow_opus: bool,
    auth: Option<std::sync::Arc<crate::AuthenticatedClient>>,
) -> Result<(RangeSource, AudioCodec, Option<u32>), NativeSourceError> {
    let (client, source, used_auth) = resolve_stream_with_retry(|| {
        let auth = auth.clone();
        async move {
            // Match ytm-rs behavior: resolve normal tracks through anonymous visionOS first
            // so web cookies/SAPISIDHASH never break public playback or bypass STREAM_CACHE.
            // Only try the signed-in client when anonymous playback requires login or is unavailable.
            match resolve_format_with_codec_fallback(
                video_id,
                quality,
                preferred_codec,
                allow_opus,
                None,
            )
            .await
            {
                Ok((client, src)) => Ok((client, src, false)),
                Err(anon_error) if auth.is_some() && should_try_authenticated(&anon_error) => {
                    match resolve_format_with_codec_fallback(
                        video_id,
                        quality,
                        preferred_codec,
                        allow_opus,
                        auth.as_deref(),
                    )
                    .await
                    {
                        Ok((client, src)) => Ok((client, src, true)),
                        Err(auth_error) => {
                            crate::android_diag(&format!(
                                "auth fallback failed vid={video_id} anon={anon_error:?} auth={auth_error:?}"
                            ));
                            // Surface the real authenticated client error instead of masking it
                            // with anonymous VISIONOS's LoginRequired.
                            Err(auth_error)
                        }
                    }
                }
                Err(error) => Err(error),
            }
        }
    })
    .await?;
    if source.codec != AudioCodec::Aac && !allow_opus {
        return Err(NativeSourceError::UnsupportedCodec(source.codec));
    }
    let refresh_id = video_id.to_owned();
    let refresh_codec = Some(source.codec);
    let refresh_length = source.length;
    // The public metadata request can succeed even when a later media range
    // needs authorization. Only use the session that opened this playback.
    let refresher: crate::native_range::UrlRefresher = std::sync::Arc::new(move |reason| {
        let id = refresh_id.clone();
        let auth = auth.clone();
        Box::pin(async move {
            let denied = reason == std::io::ErrorKind::PermissionDenied;
            if denied && visionos_hls_enabled() {
                return None;
            }
            if !used_auth {
                invalidate_cached_stream(&id, &None).await;
            }
            let client = if used_auth || denied {
                auth.as_deref()
            } else {
                None
            };
            if let Some(client) = client {
                let scope = stream_scope(Some(client)).ok()?;
                invalidate_cached_stream(&id, &scope).await;
            }
            let (_, fresh) =
                resolve_format_with_limit(&id, quality, refresh_codec, STREAM_LIMIT, client)
                    .await
                    .ok()?;
            if Some(fresh.codec) != refresh_codec || fresh.length != refresh_length {
                return None;
            }
            stream_scope(client).ok()?;
            Some(fresh.url)
        })
    });
    let mut range_source = RangeSource::with_duration_and_refresher(
        client,
        source.url,
        source.length,
        source.duration,
        Some(refresher),
    )
    .with_audio_format(source.codec, source.bitrate_bps)
    .with_loudness_db(source.loudness_db);
    if crate::audio_cache::is_enabled() && !crate::audio_cache::is_offline_indexed(video_id) {
        let written_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let header = crate::audio_cache::AudioCacheHeader {
            video_id: video_id.to_owned(),
            codec: match source.codec {
                AudioCodec::Aac => "aac".into(),
                AudioCodec::Opus => "opus".into(),
            },
            itag: source.itag,
            bitrate_bps: source.bitrate_bps,
            sample_rate: source.sample_rate,
            duration_ms: source.duration.map(|d| d.as_millis() as u64),
            loudness_db: source.loudness_db,
            premium: used_auth,
            written_unix,
        };
        range_source = range_source.with_cache_target(crate::audio_cache::current_epoch(), header);
    }
    Ok((range_source, source.codec, source.bitrate_bps))
}

struct ResolvedHls {
    segments: Vec<(f64, Url)>,
    duration: Option<Duration>,
    bitrate_bps: Option<u32>,
    loudness_db: Option<f32>,
    transport_stream: bool,
    live: Option<crate::hls_audio::HlsLiveConfig>,
}

fn should_retry_visionos(error: &NativeSourceError) -> bool {
    matches!(
        error,
        NativeSourceError::LoginRequired
            | NativeSourceError::Http(StatusCode::FORBIDDEN)
            | NativeSourceError::Unplayable
    )
}

fn visionos_body(video_id: &str, visitor: Option<&str>) -> Value {
    let mut profile = json!({
        "clientName": "VISIONOS",
        "clientVersion": CLIENT_VERSION,
        "deviceMake": "Apple",
        "deviceModel": "RealityDevice17,1",
        "osName": "visionOS",
        "osVersion": "26.5.23O471",
        "userAgent": USER_AGENT,
        "hl": "en",
        "gl": "US"
    });
    if let Some(visitor) = visitor {
        profile["visitorData"] = Value::String(visitor.to_owned());
    }
    json!({
        "videoId": video_id,
        "context": {"client": profile},
        "contentCheckOk": true,
        "racyCheckOk": true
    })
}

async fn send_visionos_once(
    client: &Client,
    video_id: &str,
    visitor: Option<&str>,
    context_label: &str,
) -> (Result<Value, NativeSourceError>, &'static str) {
    let started = Instant::now();
    let mut request = client
        .post(PLAYER)
        .header("User-Agent", USER_AGENT)
        .header("X-YouTube-Client-Name", "101")
        .header("X-YouTube-Client-Version", CLIENT_VERSION)
        .header(ORIGIN, PLAYER_ORIGIN);
    if let Some(visitor) = visitor {
        request = request.header("X-Goog-Visitor-Id", visitor);
    }
    let resp = match tokio::time::timeout(
        Duration::from_secs(8),
        request.json(&visionos_body(video_id, visitor)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} transport err elapsed={}ms",
                started.elapsed().as_millis()
            ));
            return (Err(transport("la consulta del reproductor", err)), "?");
        }
        Err(_) => {
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} timeout elapsed={}ms",
                started.elapsed().as_millis()
            ));
            return (
                Err(NativeSourceError::Timeout("la consulta del reproductor")),
                "?",
            );
        }
    };
    let ip = ip_family(resp.remote_addr());
    let status = resp.status();
    let elapsed_ms = started.elapsed().as_millis();
    if !status.is_success() {
        crate::android_diag(&format!(
            "VISIONOS[{context_label}] vid={video_id} http={} ip={ip} elapsed={elapsed_ms}ms",
            status.as_u16()
        ));
        return (Err(NativeSourceError::Http(status)), ip);
    }
    let metadata = match read_metadata(resp, "la lectura de la respuesta del reproductor").await {
        Ok(bytes) => bytes,
        Err(err) => return (Err(err), ip),
    };
    let player: Value = match serde_json::from_slice(&metadata) {
        Ok(v) => v,
        Err(_) => {
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} invalid JSON ip={ip} elapsed={elapsed_ms}ms"
            ));
            return (Err(NativeSourceError::InvalidPlayerResponse), ip);
        }
    };
    match player["playabilityStatus"]["status"].as_str() {
        Some("OK") => {
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} status=OK ip={ip} elapsed={elapsed_ms}ms"
            ));
            (Ok(player), ip)
        }
        Some("LOGIN_REQUIRED") => {
            let reason = player["playabilityStatus"]["reason"].as_str().unwrap_or("");
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} status=LOGIN_REQUIRED reason=\"{}\" ip={ip} elapsed={elapsed_ms}ms",
                sanitize_diag(reason)
            ));
            (Err(NativeSourceError::LoginRequired), ip)
        }
        Some(other) => {
            let reason = player["playabilityStatus"]["reason"].as_str().unwrap_or("");
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} status={other} reason=\"{}\" ip={ip} elapsed={elapsed_ms}ms",
                sanitize_diag(reason)
            ));
            (Err(NativeSourceError::Unplayable), ip)
        }
        None => {
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} missing playabilityStatus ip={ip} elapsed={elapsed_ms}ms"
            ));
            (Err(NativeSourceError::InvalidPlayerResponse), ip)
        }
    }
}

/// Queries anonymous `VISIONOS` matching `grapedjuice/aeri`: no web cookies, `hl: "en"`,
/// `gl: "US"`, `contentCheckOk`/`racyCheckOk`, IPv6 retry on IPv4 refusal, and one retry
/// with fresh guest `visitorData`.
async fn ask_visionos_player(
    client: &Client,
    video_id: &str,
    context_label: &str,
) -> Result<(Client, Value, Option<String>), NativeSourceError> {
    let initial_visitor = VISITOR
        .get_or_fetch(fetch_visitor_best_effort(client, HOME))
        .await?;
    let (first_res, first_ip) =
        send_visionos_once(client, video_id, initial_visitor.as_deref(), context_label).await;
    let first_err = match first_res {
        Ok(player) => return Ok((client.clone(), player, initial_visitor)),
        Err(err) => err,
    };

    let mut tried_ipv6 = false;
    let mut last_err = first_err;
    if first_ip == "V4" && should_retry_visionos(&last_err) {
        tried_ipv6 = true;
        if let Ok(v6_client) = crate::network::ipv6_client(USER_AGENT) {
            let (v6_res, _) = send_visionos_once(
                &v6_client,
                video_id,
                initial_visitor.as_deref(),
                context_label,
            )
            .await;
            match v6_res {
                Ok(player) => return Ok((v6_client, player, initial_visitor)),
                Err(v6_err) => {
                    if !is_transient_network_error(&v6_err) {
                        last_err = v6_err;
                    }
                }
            }
        } else {
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} ipv6 client unavailable"
            ));
        }
    }

    if should_retry_visionos(&last_err) {
        crate::network::reset_clients();
        let fresh_client = http_client().await.unwrap_or_else(|_| client.clone());
        let fresh_visitor = VISITOR
            .refresh(fetch_visitor_best_effort(&fresh_client, HOME))
            .await?;
        if fresh_visitor.is_some() && fresh_visitor != initial_visitor {
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} retrying with fresh visitorData on clean socket"
            ));
            let (retry_res, retry_ip) = send_visionos_once(
                &fresh_client,
                video_id,
                fresh_visitor.as_deref(),
                context_label,
            )
            .await;
            match retry_res {
                Ok(player) => return Ok((fresh_client, player, fresh_visitor)),
                Err(retry_err) => {
                    last_err = retry_err;
                    if !tried_ipv6
                        && retry_ip == "V4"
                        && should_retry_visionos(&last_err)
                        && let Ok(v6_client) = crate::network::ipv6_client(USER_AGENT)
                    {
                        let (v6_res, _) = send_visionos_once(
                            &v6_client,
                            video_id,
                            fresh_visitor.as_deref(),
                            context_label,
                        )
                        .await;
                        match v6_res {
                            Ok(player) => return Ok((v6_client, player, fresh_visitor)),
                            Err(v6_err) => {
                                if !is_transient_network_error(&v6_err) {
                                    last_err = v6_err;
                                }
                            }
                        }
                    }
                }
            }
        } else if initial_visitor.is_some()
            && matches!(
                last_err,
                NativeSourceError::LoginRequired | NativeSourceError::Http(StatusCode::FORBIDDEN)
            )
        {
            crate::android_diag(&format!(
                "VISIONOS[{context_label}] vid={video_id} retrying without visitorData on clean socket"
            ));
            let (retry_res, _) =
                send_visionos_once(&fresh_client, video_id, None, context_label).await;
            match retry_res {
                Ok(player) => return Ok((fresh_client, player, None)),
                Err(retry_err) => {
                    if !is_transient_network_error(&retry_err) {
                        last_err = retry_err;
                    }
                }
            }
        }
    }

    Err(last_err)
}

async fn resolve_hls_playlist(video_id: &str) -> Result<(Client, ResolvedHls), NativeSourceError> {
    let base_client = http_client().await?;
    let (client, player, _) = ask_visionos_player(&base_client, video_id, "hls").await?;
    let master_url = player["streamingData"]["hlsManifestUrl"]
        .as_str()
        .and_then(valid_audio_url)
        .ok_or(NativeSourceError::NoAac)?;
    let formats = player["streamingData"]["adaptiveFormats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let aac_140 = pick_original_audio_format(formats, 140);
    let track_id = aac_140.and_then(|f| f["audioTrack"]["id"].as_str());
    let bitrate_bps = aac_140
        .and_then(|f| {
            f["averageBitrate"]
                .as_u64()
                .or_else(|| f["bitrate"].as_u64())
        })
        .and_then(|v| u32::try_from(v).ok());
    let loudness_db = aac_140.and_then(|f| extract_loudness_db(&player, f));

    let master_text = fetch_hls_text(&client, master_url).await?;
    let (media_url, transport_stream) = match hls_audio_playlist_url(&master_text, "234", track_id)
        .and_then(|raw| valid_audio_url(&raw))
    {
        Some(url) => (url, false),
        None => (
            hls_muxed_playlist_url(&master_text)
                .and_then(|raw| valid_audio_url(&raw))
                .ok_or(NativeSourceError::NoAac)?,
            true,
        ),
    };
    let media_text = fetch_hls_text(&client, media_url.clone()).await?;
    let parsed = crate::hls_audio::parse_media_playlist(&media_text);
    if parsed.segments.is_empty() {
        return Err(NativeSourceError::NoAac);
    }
    if !parsed.ended {
        let is_ts = transport_stream || parsed.transport_stream;
        // Keep the last 3 segments so live playback starts close to the live edge.
        let keep = parsed.segments.len().min(3);
        let skip = parsed.segments.len() - keep;
        let segments: Vec<(f64, Url)> = parsed.segments.into_iter().skip(skip).collect();
        let media_sequence = parsed.media_sequence.saturating_add(skip as u64);
        crate::android_diag(&format!(
            "resolved LIVE HLS vid={video_id} seq={media_sequence} segs={} ts={is_ts}",
            segments.len()
        ));
        return Ok((
            client,
            ResolvedHls {
                segments,
                duration: None,
                bitrate_bps,
                loudness_db,
                transport_stream: is_ts,
                live: Some(crate::hls_audio::HlsLiveConfig {
                    media_url,
                    media_sequence,
                    target_duration: Duration::from_secs_f64(parsed.target_duration_secs),
                    transport_stream: is_ts,
                    refresher: None,
                }),
            },
        ));
    }
    if transport_stream {
        return Err(NativeSourceError::NoAac);
    }
    let duration = aac_140
        .and_then(|f| {
            f["approxDurationMs"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| f["approxDurationMs"].as_u64())
        })
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .or_else(|| (parsed.total_secs > 0.0).then(|| Duration::from_secs_f64(parsed.total_secs)));
    crate::android_diag(&format!(
        "resolved HLS vid={video_id} itag=234 segments={} dur={duration:?} loud={loudness_db:?}",
        parsed.segments.len()
    ));
    Ok((
        client,
        ResolvedHls {
            segments: parsed.segments,
            duration,
            bitrate_bps,
            loudness_db,
            transport_stream: false,
            live: None,
        },
    ))
}

/// Resolves YouTube's `itag 234` (AAC-LC) HLS audio playlist (VOD or live, with muxed
/// MPEG-TS fallback for live broadcasts) using anonymous `VISIONOS` matching `aeri`.
pub(crate) async fn stream_hls_audio(
    video_id: &str,
    _auth: Option<std::sync::Arc<crate::AuthenticatedClient>>,
) -> Result<(crate::hls_audio::HlsSource, AudioCodec, Option<u32>), NativeSourceError> {
    if !crate::is_youtube_video_id(video_id) {
        return Err(NativeSourceError::InvalidId);
    }
    let (client, mut resolved) = resolve_hls_playlist(video_id).await?;
    let refresher = if resolved.live.is_none() {
        let refresh_id = video_id.to_owned();
        let cb: crate::hls_audio::HlsRefresher = std::sync::Arc::new(move || {
            let id = refresh_id.clone();
            Box::pin(async move {
                let (_, fresh) = resolve_hls_playlist(&id).await.ok()?;
                fresh.live.is_none().then_some(fresh.segments)
            })
        });
        Some(cb)
    } else {
        if let Some(live_cfg) = resolved.live.as_mut() {
            let refresh_id = video_id.to_owned();
            let cb: crate::hls_audio::LivePlaylistRefresher = std::sync::Arc::new(move || {
                let id = refresh_id.clone();
                Box::pin(async move {
                    let (_, fresh) = resolve_hls_playlist(&id).await.ok()?;
                    fresh.live.map(|l| l.media_url)
                })
            });
            live_cfg.refresher = Some(cb);
        }
        None
    };
    let hls = crate::hls_audio::HlsSource::with_options(
        client,
        resolved.segments,
        resolved.duration,
        0,
        resolved.transport_stream,
        refresher,
        resolved.live,
    )
    .with_loudness_db(resolved.loudness_db);
    Ok((hls, AudioCodec::Aac, resolved.bitrate_bps))
}

async fn fetch_hls_text(client: &Client, url: Url) -> Result<String, NativeSourceError> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|error| transport("la consulta de manifiesto HLS", error))?;
    let bytes = read_metadata(resp, "la lectura de manifiesto HLS").await?;
    String::from_utf8(bytes).map_err(|_| NativeSourceError::InvalidPlayerResponse)
}

fn hls_audio_playlist_url(master: &str, group: &str, track_id: Option<&str>) -> Option<String> {
    let group_tag = format!("GROUP-ID=\"{group}\"");
    let renditions = || {
        master.lines().filter(|l| {
            l.starts_with("#EXT-X-MEDIA:")
                && l.contains("TYPE=AUDIO")
                && l.contains(&group_tag)
                && l.contains("URI=\"")
        })
    };
    let wanted = track_id.map(|t| format!("YT-EXT-AUDIO-CONTENT-ID=\"{t}\""));
    let line = wanted
        .and_then(|w| renditions().find(|l| l.contains(&w)))
        .or_else(|| renditions().next())?;
    let uri = &line[line.find("URI=\"")? + 5..];
    Some(uri[..uri.find('"')?].to_owned())
}

fn hls_muxed_playlist_url(master: &str) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    let mut pending_bw: Option<u64> = None;
    for line in master.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let bw = rest
                .split(',')
                .find_map(|p| p.trim().strip_prefix("BANDWIDTH="))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(u64::MAX);
            pending_bw = Some(bw);
        } else if !line.is_empty()
            && !line.starts_with('#')
            && let Some(bw) = pending_bw.take()
            && best.as_ref().is_none_or(|(b, _)| bw < *b)
        {
            best = Some((bw, line.to_owned()));
        }
    }
    best.map(|(_, url)| url)
}

/// Resolved audio source suitable for incremental offline downloads using the same
/// resolution pipeline as playback (`STREAM_LIMIT`, codec fallback, and auth fallback).
pub(crate) struct ResolvedDownloadSource {
    pub(crate) client: Client,
    pub(crate) url: Url,
    pub(crate) length: u64,
    pub(crate) content_type: &'static str,
    pub(crate) refresher: crate::native_range::UrlRefresher,
    pub(crate) used_auth: bool,
}

fn usable_download_auth(
    auth: Option<std::sync::Arc<crate::AuthenticatedClient>>,
    video_id: &str,
) -> Option<std::sync::Arc<crate::AuthenticatedClient>> {
    match auth {
        Some(client) => match client.stream_cache_scope() {
            Ok(_) => Some(client),
            Err(_) => {
                crate::android_diag(&format!(
                    "download auth lease expired vid={video_id}; degrading to anonymous"
                ));
                None
            }
        },
        None => None,
    }
}

pub(crate) async fn invalidate_download_stream(
    video_id: &str,
    auth: Option<&crate::AuthenticatedClient>,
) {
    invalidate_cached_stream(video_id, &None).await;
    if let Some(client) = auth
        && let Ok(scope) = stream_scope(Some(client))
    {
        invalidate_cached_stream(video_id, &scope).await;
    }
    crate::network::reset_clients();
}

#[allow(dead_code)]
pub(crate) async fn resolve_download_source(
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    allow_opus: bool,
    auth: Option<std::sync::Arc<crate::AuthenticatedClient>>,
) -> Result<ResolvedDownloadSource, NativeSourceError> {
    resolve_download_source_with_mode(video_id, quality, preferred_codec, allow_opus, auth, false)
        .await
}

pub(crate) async fn resolve_download_source_with_mode(
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    allow_opus: bool,
    auth: Option<std::sync::Arc<crate::AuthenticatedClient>>,
    force_auth: bool,
) -> Result<ResolvedDownloadSource, NativeSourceError> {
    let valid_auth = usable_download_auth(auth, video_id);
    if force_auth && valid_auth.is_none() {
        return Err(NativeSourceError::LoginRequired);
    }

    let (client, source, used_auth) = resolve_stream_with_retry(|| {
        let auth = valid_auth.clone();
        async move {
            if force_auth {
                let auth_client = auth.as_deref().ok_or(NativeSourceError::LoginRequired)?;
                let (client, src) = resolve_format_with_codec_fallback(
                    video_id,
                    quality,
                    preferred_codec,
                    allow_opus,
                    Some(auth_client),
                )
                .await?;
                return Ok((client, src, true));
            }
            match resolve_format_with_codec_fallback(
                video_id,
                quality,
                preferred_codec,
                allow_opus,
                None,
            )
            .await
            {
                Ok((client, src)) => Ok((client, src, false)),
                Err(error)
                    if auth.is_some()
                        && (should_try_authenticated(&error)
                            || matches!(error, NativeSourceError::Http(StatusCode::FORBIDDEN))) =>
                {
                    let (client, src) = resolve_format_with_codec_fallback(
                        video_id,
                        quality,
                        preferred_codec,
                        allow_opus,
                        auth.as_deref(),
                    )
                    .await?;
                    Ok((client, src, true))
                }
                Err(error) => Err(error),
            }
        }
    })
    .await
    .inspect_err(|err| {
        crate::android_diag(&format!(
            "download_resolve fail vid={video_id} force_auth={force_auth} err={}",
            sanitize_diag(&err.to_string())
        ));
    })?;

    if source.codec != AudioCodec::Aac && !allow_opus {
        return Err(NativeSourceError::UnsupportedCodec(source.codec));
    }

    let content_type = match source.codec {
        AudioCodec::Aac => "audio/mp4",
        AudioCodec::Opus => "audio/webm",
    };
    let refresh_id = video_id.to_owned();
    let refresh_codec = Some(source.codec);
    let refresh_length = source.length;
    let refresh_auth = used_auth.then_some(valid_auth).flatten();
    let refresher: crate::native_range::UrlRefresher = std::sync::Arc::new(move |kind| {
        let id = refresh_id.clone();
        let auth = refresh_auth.clone();
        Box::pin(async move {
            if kind == std::io::ErrorKind::PermissionDenied {
                crate::network::reset_clients();
            }
            let scope = stream_scope(auth.as_deref()).ok()?;
            invalidate_cached_stream(&id, &scope).await;
            resolve_format_with_limit(&id, quality, refresh_codec, STREAM_LIMIT, auth.as_deref())
                .await
                .ok()
                .and_then(|(_, fresh)| {
                    (Some(fresh.codec) == refresh_codec && fresh.length == refresh_length)
                        .then_some(fresh.url)
                })
        })
    });

    Ok(ResolvedDownloadSource {
        client,
        url: source.url,
        length: source.length as u64,
        content_type,
        refresher,
        used_auth,
    })
}

async fn resolve_format_with_codec_fallback(
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    allow_opus: bool,
    auth: Option<&crate::AuthenticatedClient>,
) -> Result<(Client, AacSource), NativeSourceError> {
    match resolve_format_with_limit(video_id, quality, preferred_codec, STREAM_LIMIT, auth).await {
        Err(NativeSourceError::NoAac | NativeSourceError::AudioTooLarge)
            if allow_opus && preferred_codec == Some(AudioCodec::Aac) =>
        {
            resolve_format_with_limit(
                video_id,
                quality,
                Some(AudioCodec::Opus),
                STREAM_LIMIT,
                auth,
            )
            .await
        }
        Ok((_client, src)) if src.codec == AudioCodec::Opus && !allow_opus => {
            // Fall back to the best available AAC format for the requested quality.
            resolve_format_with_limit(video_id, quality, Some(AudioCodec::Aac), STREAM_LIMIT, auth)
                .await
        }
        other => other,
    }
}

fn should_try_authenticated(error: &NativeSourceError) -> bool {
    matches!(
        error,
        NativeSourceError::LoginRequired | NativeSourceError::Unplayable | NativeSourceError::NoAac
    )
}

#[cfg(test)]
fn should_fallback_to_anonymous(error: &NativeSourceError) -> bool {
    matches!(
        error,
        NativeSourceError::LoginRequired
            | NativeSourceError::Unplayable
            | NativeSourceError::NoAac
            | NativeSourceError::InvalidPlayerResponse
            | NativeSourceError::Http(
                StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            )
    )
}

async fn resolve_stream_with_retry<T, F>(
    mut resolve: impl FnMut() -> F,
) -> Result<T, NativeSourceError>
where
    F: Future<Output = Result<T, NativeSourceError>>,
{
    let mut remaining = STREAM_RESOLVE_ATTEMPTS;
    loop {
        remaining -= 1;
        match resolve().await {
            Err(error) if remaining > 0 && retryable_stream_error(&error) => {
                let attempt = STREAM_RESOLVE_ATTEMPTS - remaining;
                tokio::time::sleep(STREAM_RESOLVE_DELAY * attempt).await;
            }
            result => return result,
        }
    }
}

fn retryable_stream_error(error: &NativeSourceError) -> bool {
    match error {
        NativeSourceError::Timeout(_) => true,
        NativeSourceError::Transport { source, .. } => {
            source.is_connect() || source.is_request() || source.is_body()
        }
        NativeSourceError::Http(status) => matches!(
            *status,
            StatusCode::REQUEST_TIMEOUT
                | StatusCode::TOO_MANY_REQUESTS
                | StatusCode::INTERNAL_SERVER_ERROR
                | StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT
        ),
        _ => false,
    }
}

async fn resolve_aac(video_id: &str) -> Result<(Client, AacSource), NativeSourceError> {
    resolve_format_with_limit(
        video_id,
        AudioQuality::High,
        Some(AudioCodec::Aac),
        FULL_LIMIT,
        None,
    )
    .await
}

async fn resolve_ios_producer_format(
    client: &Client,
    video_id: &str,
    visitor: Option<&str>,
    quality: AudioQuality,
    max_length: usize,
) -> Result<AacSource, NativeSourceError> {
    let mut profile = json!({
        "clientName": "IOS_PRODUCER",
        "clientVersion": IOS_PRODUCER_VERSION,
        "deviceMake": "Apple",
        "deviceModel": "iPhone16,2",
        "osName": "iPhone",
        "osVersion": "18.3.2.22D82",
        "userAgent": IOS_PRODUCER_UA,
        "hl": "en",
        "gl": "US"
    });
    let mut request = client
        .post(PLAYER)
        .header("User-Agent", IOS_PRODUCER_UA)
        .header("X-YouTube-Client-Name", "92")
        .header("X-YouTube-Client-Version", IOS_PRODUCER_VERSION)
        .header(ORIGIN, PLAYER_ORIGIN);
    if let Some(v) = visitor {
        request = request.header("X-Goog-Visitor-Id", v);
        profile["visitorData"] = Value::String(v.to_owned());
    }
    let started = Instant::now();
    let resp = request
        .json(&json!({
            "videoId": video_id,
            "context": {"client": profile},
            "contentCheckOk": true,
            "racyCheckOk": true
        }))
        .send()
        .await
        .map_err(|error| transport("la consulta iOS Producer del reproductor", error))?;
    let ip = ip_family(resp.remote_addr());
    let status = resp.status();
    let elapsed_ms = started.elapsed().as_millis();
    if !status.is_success() {
        crate::android_diag(&format!(
            "IOS_PRODUCER vid={video_id} http={} ip={ip} elapsed={elapsed_ms}ms",
            status.as_u16()
        ));
        return Err(NativeSourceError::Http(status));
    }
    let metadata = read_metadata(resp, "la lectura iOS Producer del reproductor").await?;
    let player: Value =
        serde_json::from_slice(&metadata).map_err(|_| NativeSourceError::InvalidPlayerResponse)?;
    let res = select_format_with_limit(&player, quality, Some(AudioCodec::Aac), max_length);
    if res.is_err() {
        let p_status = player["playabilityStatus"]["status"]
            .as_str()
            .unwrap_or("?");
        let reason = player["playabilityStatus"]["reason"].as_str().unwrap_or("");
        crate::android_diag(&format!(
            "IOS_PRODUCER vid={video_id} status={p_status} reason=\"{}\" ip={ip} elapsed={elapsed_ms}ms",
            sanitize_diag(reason)
        ));
    }
    res
}

async fn resolve_format_with_limit(
    video_id: &str,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    max_length: usize,
    auth: Option<&crate::AuthenticatedClient>,
) -> Result<(Client, AacSource), NativeSourceError> {
    if !crate::is_youtube_video_id(video_id) {
        return Err(NativeSourceError::InvalidId);
    }

    let scope = stream_scope(auth)?;
    let base_client = http_client().await?;
    if let Some(cached) = get_cached_stream(video_id, quality, preferred_codec, &scope).await
        && cached.length <= max_length
    {
        stream_scope(auth)?;
        return Ok((base_client, cached));
    }

    // Signed-in resolution never sends web cookies to VISIONOS (matching `grapedjuice/aeri`).
    // It rotates Google cookies (throttled), tries WEB_REMIX only for Premium accounts,
    // and rescues non-Premium accounts with TVHTML5 (Cobalt -> Samsung) using the session
    // visitorData. Errors are surfaced directly without masking behind VISIONOS.
    if let Some(auth_client) = auth {
        if matches!(
            auth_client
                .rotate_cookies_endpoint(&base_client, false)
                .await,
            Err(crate::AuthenticatedError::Rejected)
        ) {
            return Err(NativeSourceError::LoginRequired);
        }
        let mut last_err: Option<NativeSourceError> = None;

        if !is_client_refused(video_id, ClientKind::WebMusic)
            && crate::web_music_stream::has_premium(&base_client, auth_client).await
        {
            match crate::web_music_stream::resolve_stream(
                &base_client,
                auth_client,
                video_id,
                quality,
                preferred_codec,
                max_length,
            )
            .await
            {
                Ok(s) => {
                    let format = AacSource {
                        url: s.url,
                        length: s.length,
                        codec: s.codec,
                        itag: None,
                        bitrate_bps: s.bitrate_bps,
                        sample_rate: None,
                        duration: s.duration,
                        loudness_db: s.loudness_db,
                    };
                    put_cached_stream(
                        video_id,
                        quality,
                        preferred_codec,
                        scope,
                        format.clone(),
                        None,
                    )
                    .await;
                    crate::android_diag(&format!(
                        "resolved vid={video_id} client=WEB_REMIX codec={:?} br={:?} len={} dur={:?}",
                        format.codec, format.bitrate_bps, format.length, format.duration
                    ));
                    return Ok((base_client, format));
                }
                Err(web_err) => {
                    if !is_transient_network_error(&web_err)
                        && !matches!(web_err, NativeSourceError::NoAac)
                    {
                        note_client_refusal(video_id, ClientKind::WebMusic);
                    }
                    last_err = Some(web_err);
                }
            }
        }

        let tv_refused = is_client_refused(video_id, ClientKind::TvHtml5);
        let tv_resting = is_tv_resting();
        if !tv_refused && !tv_resting {
            let tv_visitor = match auth_client.ensure_visitor_data(&base_client).await {
                Some(v) => Some(v),
                None => VISITOR
                    .get_or_fetch(fetch_visitor_best_effort(&base_client, HOME))
                    .await
                    .ok()
                    .flatten(),
            };
            let asked_at = Instant::now();
            match crate::tv_stream::resolve_stream(
                &base_client,
                auth_client,
                video_id,
                tv_visitor.as_deref(),
                quality,
                preferred_codec,
                max_length,
            )
            .await
            {
                Ok(s) => {
                    note_tv_worked(asked_at);
                    let format = AacSource {
                        url: s.url,
                        length: s.length,
                        codec: s.codec,
                        itag: None,
                        bitrate_bps: s.bitrate_bps,
                        sample_rate: None,
                        duration: s.duration,
                        loudness_db: s.loudness_db,
                    };
                    put_cached_stream(
                        video_id,
                        quality,
                        preferred_codec,
                        scope,
                        format.clone(),
                        None,
                    )
                    .await;
                    crate::android_diag(&format!(
                        "resolved vid={video_id} client=TVHTML5 codec={:?} br={:?} len={} dur={:?}",
                        format.codec, format.bitrate_bps, format.length, format.duration
                    ));
                    return Ok((base_client, format));
                }
                Err(tv_failure) => {
                    if !is_transient_network_error(&tv_failure.error)
                        && !matches!(tv_failure.error, NativeSourceError::NoAac)
                    {
                        note_client_refusal(video_id, ClientKind::TvHtml5);
                    }
                    if tv_failure.turned_away {
                        note_tv_refused(false, Instant::now());
                    }
                    last_err = Some(tv_failure.error);
                }
            }
        } else {
            crate::android_diag(&format!(
                "TVHTML5 skipped vid={video_id} refused={tv_refused} resting={tv_resting}"
            ));
        }

        return Err(last_err.unwrap_or(NativeSourceError::Unplayable));
    }

    // Anonymous path: VISIONOS (always without web cookies), IPv6 retry, fresh visitor retry.
    let (client, player, visitor) = ask_visionos_player(&base_client, video_id, "stream").await?;
    let primary_result = if cfg!(target_os = "android") {
        android_stream_format(&player, quality, preferred_codec, max_length)
    } else {
        select_format_with_limit(&player, quality, preferred_codec, max_length)
    };
    let format = match primary_result {
        Ok(format) => format,
        Err(err @ (NativeSourceError::Unplayable | NativeSourceError::NoAac))
            if preferred_codec != Some(AudioCodec::Opus)
                && !is_client_refused(video_id, ClientKind::IosProducer) =>
        {
            match resolve_ios_producer_format(
                &client,
                video_id,
                visitor.as_deref(),
                quality,
                max_length,
            )
            .await
            {
                Ok(ios_format) => {
                    crate::android_diag(&format!(
                        "resolved IOS_PRODUCER fallback vid={video_id} br={:?} len={}",
                        ios_format.bitrate_bps, ios_format.length
                    ));
                    ios_format
                }
                Err(fallback_err) => {
                    if !is_transient_network_error(&fallback_err) {
                        note_client_refusal(video_id, ClientKind::IosProducer);
                    }
                    return Err(err);
                }
            }
        }
        Err(err) => return Err(err),
    };
    let scope = stream_scope(auth)?;
    let reported_lifetime = player
        .pointer("/streamingData/expiresInSeconds")
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
        .map(Duration::from_secs);
    // Keep the other offered codec so a decoder failure can switch sources
    // without another player request. Never cache a different codec as that candidate.
    if max_length == STREAM_LIMIT {
        let alternate = match format.codec {
            AudioCodec::Aac => AudioCodec::Opus,
            AudioCodec::Opus => AudioCodec::Aac,
        };
        if let Ok(candidate) =
            select_format_with_limit(&player, quality, Some(alternate), STREAM_LIMIT)
            && candidate.codec == alternate
        {
            put_cached_stream(
                video_id,
                quality,
                Some(alternate),
                scope.clone(),
                candidate,
                reported_lifetime,
            )
            .await;
        }
    }
    put_cached_stream(
        video_id,
        quality,
        preferred_codec,
        scope,
        format.clone(),
        reported_lifetime,
    )
    .await;
    crate::android_diag(&format!(
        "resolved vid={video_id} codec={:?} br={:?} len={} dur={:?} auth={} host={:?}",
        format.codec,
        format.bitrate_bps,
        format.length,
        format.duration,
        auth.is_some(),
        format.url.host_str()
    ));
    Ok((client, format))
}

// Android's AAC decoder starts from the initial range. WebM/Opus now streams
// progressively too, while preferring AAC by default when no codec is requested.
fn android_stream_format(
    player: &Value,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    max_length: usize,
) -> Result<AacSource, NativeSourceError> {
    if preferred_codec.is_none() && quality != AudioQuality::Best {
        match select_format_with_limit(player, quality, Some(AudioCodec::Aac), max_length) {
            Ok(source) => return Ok(source),
            Err(NativeSourceError::NoAac | NativeSourceError::AudioTooLarge) => {}
            Err(error) => return Err(error),
        }
    }
    select_format_with_limit(player, quality, preferred_codec, max_length)
}

async fn fetch_visitor_best_effort(
    client: &Client,
    home: &str,
) -> Result<Option<String>, NativeSourceError> {
    match tokio::time::timeout(VISITOR_TIMEOUT, fetch_visitor(client, home)).await {
        Ok(Ok(visitor)) => Ok(visitor),
        Ok(Err(_)) | Err(_) => Ok(None),
    }
}

async fn fetch_visitor(client: &Client, home: &str) -> Result<Option<String>, NativeSourceError> {
    let home = client
        .get(home)
        .send()
        .await
        .map_err(|error| transport("la consulta de la portada", error))?;
    let home = read_metadata(home, "la lectura de la portada").await?;
    Ok(extract_visitor_data(
        std::str::from_utf8(&home).unwrap_or_default(),
    ))
}

pub(crate) fn extract_visitor_data(html: &str) -> Option<String> {
    html.match_indices("\"VISITOR_DATA\"")
        .find_map(|(index, key)| {
            let value = html[index + key.len()..].trim_start().strip_prefix(':')?;
            let visitor = serde_json::Deserializer::from_str(value)
                .into_iter::<String>()
                .next()?
                .ok()?;
            (!visitor.is_empty()
                && visitor.len() <= 4096
                && visitor.bytes().all(|byte| byte.is_ascii_graphic()))
            .then_some(visitor)
        })
}

#[cfg(test)]
fn select_aac(response: &Value) -> Result<AacSource, NativeSourceError> {
    select_format(response, AudioQuality::High, Some(AudioCodec::Aac))
}

#[cfg(test)]
fn select_format(
    response: &Value,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
) -> Result<AacSource, NativeSourceError> {
    select_format_with_limit(response, quality, preferred_codec, FULL_LIMIT)
}

/// Returns `true` when YouTube's protobuf `xtags` marks a format as `acont=original`.
pub(crate) fn is_original_xtags(xtags: &str) -> bool {
    use base64::Engine;
    const PAIR: &[u8] = b"\x05acont\x12\x08original";
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(xtags.trim_end_matches('='))
        .is_ok_and(|bytes| bytes.windows(PAIR.len()).any(|w| w == PAIR))
}

/// Picks the original-language audio format matching `itag` (`acont=original`, else
/// `audioIsDefault == true`, else first match).
fn pick_original_audio_format(formats: &[Value], itag: u64) -> Option<&Value> {
    let same = || formats.iter().filter(|f| f["itag"].as_u64() == Some(itag));
    same()
        .find(|f| f["xtags"].as_str().is_some_and(is_original_xtags))
        .or_else(|| same().find(|f| f["audioTrack"]["audioIsDefault"] == true))
        .or_else(|| same().next())
}

/// Extracts loudness relative to YouTube's -14 LUFS target (positive = louder).
pub(crate) fn extract_loudness_db(player: &Value, format: &Value) -> Option<f32> {
    format["loudnessDb"]
        .as_f64()
        .filter(|v| v.is_finite())
        .map(|v| v as f32)
        .or_else(|| {
            let a = &player["playerConfig"]["audioConfig"];
            let track = a["trackAbsoluteLoudnessLkfs"]
                .as_f64()
                .or_else(|| a["perceptualLoudnessDb"].as_f64())?;
            let target = a["loudnessTargetLkfs"].as_f64().unwrap_or(-14.0);
            let db = track - target;
            db.is_finite().then_some(db as f32)
        })
}

fn select_format_with_limit(
    response: &Value,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    max_length: usize,
) -> Result<AacSource, NativeSourceError> {
    match response["playabilityStatus"]["status"].as_str() {
        Some("OK") => {}
        Some("LOGIN_REQUIRED") => return Err(NativeSourceError::LoginRequired),
        Some(_) => return Err(NativeSourceError::Unplayable),
        None => return Err(NativeSourceError::InvalidPlayerResponse),
    }

    let formats = response["streamingData"]["adaptiveFormats"]
        .as_array()
        .ok_or(NativeSourceError::NoAac)?;
    let fallback_duration = response["videoDetails"]["lengthSeconds"]
        .as_str()
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| response["videoDetails"]["lengthSeconds"].as_u64())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs);
    let mut oversized = false;
    let mut candidates: Vec<(AacSource, u8)> = Vec::new();
    for format in formats {
        let itag = format["itag"].as_u64();
        let mime = format["mimeType"]
            .as_str()
            .and_then(|mime| mime.split(';').next())
            .map(str::trim);
        let codec = match (itag, mime) {
            (Some(140 | 139 | 141), Some("audio/mp4")) => AudioCodec::Aac,
            (Some(249 | 250 | 251), Some("audio/webm")) => AudioCodec::Opus,
            _ => continue,
        };
        let Some(url) = format["url"].as_str().and_then(valid_audio_url) else {
            continue;
        };
        let Some(length) = format["contentLength"]
            .as_str()
            .and_then(|length| length.parse::<usize>().ok())
            .filter(|length| *length > 0)
        else {
            continue;
        };
        if length > max_length {
            oversized = true;
            continue;
        }
        let bitrate_bps = format["averageBitrate"]
            .as_u64()
            .or_else(|| format["bitrate"].as_u64())
            .and_then(|value| u32::try_from(value).ok());
        let duration = format["approxDurationMs"]
            .as_str()
            .and_then(|v| v.parse::<u64>().ok())
            .or_else(|| format["approxDurationMs"].as_u64())
            .filter(|&ms| ms > 0)
            .map(Duration::from_millis)
            .or(fallback_duration);
        let loudness_db = extract_loudness_db(response, format);
        let lang_rank = if format["xtags"].as_str().is_some_and(is_original_xtags) {
            0u8
        } else if format["audioTrack"]["audioIsDefault"] == true {
            1u8
        } else {
            2u8
        };
        let sample_rate = format["audioSampleRate"]
            .as_str()
            .and_then(|value| value.parse::<u32>().ok())
            .or_else(|| {
                format["audioSampleRate"]
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
            });
        candidates.push((
            AacSource {
                url,
                length,
                codec,
                itag: itag.and_then(|v| u32::try_from(v).ok()),
                bitrate_bps,
                sample_rate,
                duration,
                loudness_db,
            },
            lang_rank,
        ));
    }

    let prefer_original = |items: Vec<(AacSource, u8)>| -> Vec<AacSource> {
        let best_rank = items.iter().map(|(_, r)| *r).min().unwrap_or(2);
        items
            .into_iter()
            .filter(|(_, r)| *r == best_rank)
            .map(|(c, _)| c)
            .collect()
    };

    let filter_codec = |target: AudioCodec| -> Vec<(AacSource, u8)> {
        candidates
            .iter()
            .filter(|(c, _)| c.codec == target)
            .cloned()
            .collect()
    };

    let pool = match preferred_codec {
        Some(codec) => {
            let matching = filter_codec(codec);
            if !matching.is_empty() {
                prefer_original(matching)
            } else if codec == AudioCodec::Aac {
                Vec::new()
            } else {
                prefer_original(candidates)
            }
        }
        None => prefer_original(candidates),
    };

    pick_by_quality(pool, quality).ok_or(if oversized {
        NativeSourceError::AudioTooLarge
    } else {
        NativeSourceError::NoAac
    })
}

fn pick_by_quality(mut candidates: Vec<AacSource>, quality: AudioQuality) -> Option<AacSource> {
    if candidates.is_empty() {
        return None;
    }
    let target = quality.target_bitrate();
    candidates.sort_by_key(|c| {
        let bitrate = c.bitrate_bps.unwrap_or(128_000);
        if quality == AudioQuality::Best {
            (0_u32, u32::MAX - bitrate)
        } else if bitrate <= target {
            (0_u32, target - bitrate)
        } else {
            (1_u32, bitrate - target)
        }
    });
    candidates.into_iter().next()
}

/// Lists valid direct audio formats from a player JSON payload without exposing URLs.
pub fn parse_format_options(response: &Value) -> Result<Vec<AudioFormatOption>, NativeSourceError> {
    match response["playabilityStatus"]["status"].as_str() {
        Some("OK") => {}
        Some("LOGIN_REQUIRED") => return Err(NativeSourceError::LoginRequired),
        Some(_) => return Err(NativeSourceError::Unplayable),
        None => return Err(NativeSourceError::InvalidPlayerResponse),
    }
    let formats = response["streamingData"]["adaptiveFormats"]
        .as_array()
        .ok_or(NativeSourceError::NoAac)?;
    let mut options = Vec::new();
    for format in formats {
        let Some(itag) = format["itag"].as_u64().and_then(|v| u32::try_from(v).ok()) else {
            continue;
        };
        let mime = format["mimeType"]
            .as_str()
            .and_then(|mime| mime.split(';').next())
            .map(str::trim);
        let codec = match (itag, mime) {
            (139 | 140 | 141, Some("audio/mp4")) => AudioCodec::Aac,
            (249 | 250 | 251, Some("audio/webm")) => AudioCodec::Opus,
            _ => continue,
        };
        if format["url"].as_str().and_then(valid_audio_url).is_none() {
            continue;
        }
        let Some(content_length) = format["contentLength"]
            .as_str()
            .and_then(|length| length.parse::<usize>().ok())
            .filter(|length| *length > 0 && *length <= STREAM_LIMIT)
        else {
            continue;
        };
        let bitrate_bps = format["bitrate"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok());
        options.push(AudioFormatOption {
            codec,
            itag,
            bitrate_bps,
            content_length,
        });
    }
    Ok(options)
}

fn valid_audio_url(url: &str) -> Option<Url> {
    let parsed = Url::parse(url).ok()?;
    (parsed.scheme() == "https"
        && parsed
            .host_str()
            .is_some_and(|host| host.ends_with(".googlevideo.com"))
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed.fragment().is_none())
    .then_some(parsed)
}

async fn download_aac(
    client: &Client,
    source: AacSource,
    preview: bool,
) -> Result<Vec<u8>, NativeSourceError> {
    let length = if preview {
        source.length.min(PREVIEW_LIMIT)
    } else {
        source.length
    };
    let mut response = client
        .get(source.url)
        .header(RANGE, format!("bytes=0-{}", length - 1))
        .send()
        .await
        .map_err(|error| transport("la conexión con la fuente AAC", error))?;
    let status = response.status();
    match status {
        StatusCode::OK => {
            if response
                .content_length()
                .is_some_and(|value| value != source.length as u64)
            {
                return Err(NativeSourceError::IncompleteAudio);
            }
        }
        StatusCode::PARTIAL_CONTENT => {
            if !response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|range| valid_prefix_range(range, source.length, length))
                || response
                    .content_length()
                    .is_some_and(|value| value != length as u64)
            {
                return Err(NativeSourceError::IncompleteAudio);
            }
        }
        _ => return Err(NativeSourceError::Http(status)),
    }

    let mut bytes = Vec::with_capacity(length);
    let allow_prefix = preview && status == StatusCode::OK;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| transport("la descarga del audio AAC", error))?
    {
        let remaining = length - bytes.len();
        if chunk.len() > remaining && !allow_prefix {
            return Err(NativeSourceError::IncompleteAudio);
        }
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if allow_prefix && bytes.len() == length {
            break;
        }
    }
    if bytes.len() != length {
        return Err(NativeSourceError::IncompleteAudio);
    }
    Ok(bytes)
}

fn valid_prefix_range(header: &str, total: usize, received: usize) -> bool {
    header
        .strip_prefix("bytes 0-")
        .and_then(|range| range.split_once('/'))
        .is_some_and(|(end, size)| {
            end.parse::<usize>().ok().and_then(|end| end.checked_add(1)) == Some(received)
                && size.parse::<usize>().ok() == Some(total)
        })
}

async fn read_metadata(
    mut response: Response,
    stage: &'static str,
) -> Result<Vec<u8>, NativeSourceError> {
    let status = response.status();
    if !status.is_success() {
        return Err(NativeSourceError::Http(status));
    }
    if response
        .content_length()
        .is_some_and(|size| size > METADATA_LIMIT as u64)
    {
        return Err(NativeSourceError::MetadataTooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| transport(stage, error))?
    {
        if chunk.len() > METADATA_LIMIT - bytes.len() {
            return Err(NativeSourceError::MetadataTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn transport(stage: &'static str, error: reqwest::Error) -> NativeSourceError {
    if error.is_timeout() {
        NativeSourceError::Timeout(stage)
    } else {
        NativeSourceError::Transport {
            stage,
            source: error.without_url(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn authenticated_cache_separates_clients_and_respects_revocation_and_url_expiry() {
        let now = SystemTime::now();
        let mut sessions = crate::auth::SessionManager::default();
        sessions
            .activate("cache-test", now + Duration::from_secs(900))
            .unwrap();
        let owner = std::sync::Arc::new(());
        let other_channel = std::sync::Arc::new(());
        let lease = sessions.lease().unwrap();
        let scope = Some((std::sync::Arc::downgrade(&owner), lease.clone()));
        let other = Some((std::sync::Arc::downgrade(&other_channel), lease));
        let epoch = now.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let media = |expire| AacSource {
            url: Url::parse(&format!(
                "https://r1.googlevideo.com/videoplayback?expire={expire}"
            ))
            .unwrap(),
            length: 16,
            codec: AudioCodec::Aac,
            itag: Some(140),
            bitrate_bps: None,
            sample_rate: Some(44_100),
            duration: None,
            loudness_db: None,
        };
        let quality = AudioQuality::High;
        put_cached_stream(
            "scope-test1",
            quality,
            None,
            scope.clone(),
            media(epoch + 40),
            None,
        )
        .await;
        assert!(
            get_cached_stream("scope-test1", quality, None, &scope)
                .await
                .is_some()
        );
        assert!(
            get_cached_stream("scope-test1", quality, None, &other)
                .await
                .is_none()
        );
        assert!(
            get_cached_stream("scope-test1", quality, None, &None)
                .await
                .is_none()
        );
        put_cached_stream(
            "scope-test2",
            quality,
            None,
            scope.clone(),
            media(epoch - 1),
            Some(STREAM_CACHE_TTL),
        )
        .await;
        assert!(
            get_cached_stream("scope-test2", quality, None, &scope)
                .await
                .is_none()
        );
        sessions.sign_out();
        assert!(
            get_cached_stream("scope-test1", quality, None, &scope)
                .await
                .is_none()
        );
    }
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn stream_resolution_recovers_from_a_transient_error() {
        let mut attempts = 0;
        let result = resolve_stream_with_retry(|| {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(NativeSourceError::Http(StatusCode::SERVICE_UNAVAILABLE))
            } else {
                Ok("resolved")
            })
        })
        .await;
        assert_eq!(result.unwrap(), "resolved");
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn stream_resolution_limits_attempts_and_skips_permanent_errors() {
        for (status, expected) in [
            (StatusCode::GATEWAY_TIMEOUT, STREAM_RESOLVE_ATTEMPTS),
            (StatusCode::FORBIDDEN, 1),
        ] {
            let mut attempts = 0;
            let result: Result<(), _> = resolve_stream_with_retry(|| {
                attempts += 1;
                std::future::ready(Err(NativeSourceError::Http(status)))
            })
            .await;
            assert!(matches!(result, Err(NativeSourceError::Http(actual)) if actual == status));
            assert_eq!(attempts, expected);
        }
    }

    fn response(url: &str, length: &str) -> Value {
        json!({
            "playabilityStatus": {"status": "OK"},
            "streamingData": {"adaptiveFormats": [
                {"itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "url": url, "contentLength": length},
                {"itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "url": url, "contentLength": length}
            ]}
        })
    }

    #[test]
    fn selects_only_a_direct_bounded_aac_source() {
        let source = select_aac(&response(
            "https://r1.googlevideo.com/videoplayback",
            "1234",
        ))
        .unwrap();
        assert_eq!(source.length, 1234);
        assert_eq!(source.url.host_str(), Some("r1.googlevideo.com"));
        for url in [
            "https://r1.googlevideo.com.example.org/videoplayback",
            "https://user@r1.googlevideo.com/videoplayback",
            "https://r1.googlevideo.com:8443/videoplayback",
            "https://r1.googlevideo.com/videoplayback#fragment",
            "http://r1.googlevideo.com/videoplayback",
        ] {
            assert!(select_aac(&response(url, "1234")).is_err());
        }
        for length in ["", "0", "16777217", "-512"] {
            assert!(
                select_aac(&response(
                    "https://r1.googlevideo.com/videoplayback",
                    length
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn refuses_sign_in_and_never_reads_a_cipher() {
        let mut data = response("https://r1.googlevideo.com/videoplayback", "1024");
        data["playabilityStatus"]["status"] = json!("LOGIN_REQUIRED");
        assert!(matches!(
            select_aac(&data),
            Err(NativeSourceError::LoginRequired)
        ));
        data["playabilityStatus"]["status"] = json!("OK");
        data["streamingData"]["adaptiveFormats"][1]["url"] = Value::Null;
        data["streamingData"]["adaptiveFormats"][1]["signatureCipher"] = json!("opaque");
        assert!(matches!(select_aac(&data), Err(NativeSourceError::NoAac)));
    }

    #[test]
    fn preview_range_must_be_a_prefix_of_the_expected_audio() {
        assert!(valid_prefix_range("bytes 0-1023/8000", 8000, 1024));
        assert!(!valid_prefix_range("bytes 100-1023/8000", 8000, 1024));
        assert!(!valid_prefix_range("bytes 0-1022/8000", 8000, 1024));
        assert!(!valid_prefix_range("bytes 0-1023/7999", 8000, 1024));
        assert!(!valid_prefix_range("bytes 0-1023/*", 8000, 1024));
    }

    #[tokio::test]
    async fn concurrent_playback_reuses_the_same_visitor_until_expiration() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"VISITOR_DATA":"guest"}"#)
                    .set_delay(Duration::from_millis(30)),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = Client::new();
        let cache = VisitorCache::default();
        let home = server.uri();
        let (first, concurrent) = tokio::join!(
            cache.get_or_fetch(fetch_visitor(&client, &home)),
            cache.get_or_fetch(fetch_visitor(&client, &home)),
        );
        assert_eq!(first.unwrap().as_deref(), Some("guest"));
        assert_eq!(concurrent.unwrap().as_deref(), Some("guest"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        cache.value.lock().await.as_mut().unwrap().expires_at = Instant::now();
        let refreshed = cache.get_or_fetch(fetch_visitor(&client, &home)).await;
        assert_eq!(refreshed.unwrap().as_deref(), Some("guest"));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn full_download_rejects_a_successful_but_truncated_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/aac"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![1, 2, 3]))
            .expect(1)
            .mount(&server)
            .await;
        let source = AacSource {
            url: Url::parse(&format!("{}/aac", server.uri())).unwrap(),
            length: 4,
            codec: AudioCodec::Aac,
            itag: Some(140),
            bitrate_bps: None,
            sample_rate: None,
            duration: None,
            loudness_db: None,
        };
        assert!(matches!(
            download_aac(&Client::new(), source, false).await,
            Err(NativeSourceError::IncompleteAudio)
        ));
    }

    #[tokio::test]
    async fn preview_sends_and_checks_the_requested_range() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/aac"))
            .and(header("range", "bytes=0-393215"))
            .respond_with(
                ResponseTemplate::new(206)
                    .append_header("content-range", "bytes 0-393215/800000")
                    .set_body_bytes(vec![1; PREVIEW_LIMIT]),
            )
            .expect(1)
            .mount(&server)
            .await;
        let source = AacSource {
            url: Url::parse(&format!("{}/aac", server.uri())).unwrap(),
            length: 800_000,
            codec: AudioCodec::Aac,
            itag: Some(140),
            bitrate_bps: None,
            sample_rate: None,
            duration: None,
            loudness_db: None,
        };
        assert_eq!(
            download_aac(&Client::new(), source, true)
                .await
                .unwrap()
                .len(),
            PREVIEW_LIMIT
        );
    }

    #[tokio::test]
    async fn a_partial_response_must_match_its_declared_range() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/aac"))
            .and(header("range", "bytes=0-3"))
            .respond_with(
                ResponseTemplate::new(206)
                    .append_header("content-range", "bytes 0-3/4")
                    .set_body_bytes(vec![1, 2, 3, 4, 5]),
            )
            .expect(1)
            .mount(&server)
            .await;
        let source = AacSource {
            url: Url::parse(&format!("{}/aac", server.uri())).unwrap(),
            length: 4,
            codec: AudioCodec::Aac,
            itag: Some(140),
            bitrate_bps: None,
            sample_rate: None,
            duration: None,
            loudness_db: None,
        };
        assert!(matches!(
            download_aac(&Client::new(), source, true).await,
            Err(NativeSourceError::IncompleteAudio)
        ));
    }

    #[test]
    fn selects_format_by_quality_and_codec_preference() {
        let payload = json!({
            "playabilityStatus": {"status": "OK"},
            "streamingData": {"adaptiveFormats": [
                {"itag": 139, "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"", "url": "https://r1.googlevideo.com/low", "contentLength": "1000", "bitrate": 48_000},
                {"itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "url": "https://r1.googlevideo.com/med", "contentLength": "2000", "bitrate": 128_000},
                {"itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "url": "https://r1.googlevideo.com/opus", "contentLength": "3000", "bitrate": 160_000}
            ]}
        });

        let progressive =
            android_stream_format(&payload, AudioQuality::High, None, FULL_LIMIT).unwrap();
        assert_eq!(progressive.codec, AudioCodec::Aac);
        assert_eq!(progressive.bitrate_bps, Some(128_000));
        let explicit = android_stream_format(
            &payload,
            AudioQuality::High,
            Some(AudioCodec::Opus),
            FULL_LIMIT,
        )
        .unwrap();
        assert_eq!(explicit.codec, AudioCodec::Opus);
        let only_opus = json!({
            "playabilityStatus": {"status": "OK"},
            "streamingData": {"adaptiveFormats": [payload["streamingData"]["adaptiveFormats"][2].clone()]}
        });
        assert_eq!(
            android_stream_format(&only_opus, AudioQuality::High, None, FULL_LIMIT)
                .unwrap()
                .codec,
            AudioCodec::Opus
        );
        let options = parse_format_options(&payload).unwrap();
        assert_eq!(options.len(), 3);
        assert_eq!(options[2].codec, AudioCodec::Opus);
        assert_eq!(options[2].itag, 251);

        let low = select_format(&payload, AudioQuality::Low, Some(AudioCodec::Aac)).unwrap();
        assert_eq!(low.codec, AudioCodec::Aac);
        assert_eq!(low.bitrate_bps, Some(48_000));

        let best = select_format(&payload, AudioQuality::Best, None).unwrap();
        assert_eq!(best.codec, AudioCodec::Opus);
        assert_eq!(best.bitrate_bps, Some(160_000));

        let opus = select_format(&payload, AudioQuality::High, Some(AudioCodec::Opus)).unwrap();
        assert_eq!(opus.codec, AudioCodec::Opus);
        assert_eq!(opus.bitrate_bps, Some(160_000));

        let large_payload = response("https://r1.googlevideo.com/large", "33554432");
        assert!(matches!(
            select_format_with_limit(&large_payload, AudioQuality::High, None, FULL_LIMIT),
            Err(NativeSourceError::AudioTooLarge)
        ));
        let streamed =
            select_format_with_limit(&large_payload, AudioQuality::High, None, STREAM_LIMIT)
                .unwrap();
        assert_eq!(streamed.length, 33_554_432);
    }

    #[test]
    fn authenticated_player_errors_trigger_anonymous_fallback() {
        assert!(should_try_authenticated(&NativeSourceError::LoginRequired));
        assert!(should_try_authenticated(&NativeSourceError::Unplayable));
        assert!(should_try_authenticated(&NativeSourceError::NoAac));
        assert!(!should_try_authenticated(&NativeSourceError::InvalidId));

        assert!(should_fallback_to_anonymous(
            &NativeSourceError::LoginRequired
        ));
        assert!(should_fallback_to_anonymous(&NativeSourceError::Unplayable));
        assert!(should_fallback_to_anonymous(&NativeSourceError::NoAac));
        assert!(should_fallback_to_anonymous(
            &NativeSourceError::InvalidPlayerResponse
        ));
        assert!(should_fallback_to_anonymous(&NativeSourceError::Http(
            StatusCode::BAD_REQUEST
        )));
        assert!(should_fallback_to_anonymous(&NativeSourceError::Http(
            StatusCode::UNAUTHORIZED
        )));
        assert!(should_fallback_to_anonymous(&NativeSourceError::Http(
            StatusCode::FORBIDDEN
        )));
        assert!(!should_fallback_to_anonymous(&NativeSourceError::InvalidId));
        assert!(!should_fallback_to_anonymous(&NativeSourceError::Timeout(
            "la consulta del reproductor"
        )));
    }

    #[test]
    fn sanitizes_diag_and_redacts_urls() {
        let noisy = "error\nwith\ttabs https://r1.googlevideo.com/videoplayback?sig=secret done";
        assert_eq!(sanitize_diag(noisy), "error with tabs done");
        let long = "a".repeat(220);
        assert_eq!(sanitize_diag(&long).len(), 160);
    }

    #[test]
    fn maps_socket_ip_family() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
        assert_eq!(
            ip_family(Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443))),
            "V4"
        );
        assert_eq!(
            ip_family(Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443))),
            "V6"
        );
        assert_eq!(ip_family(None), "?");
    }

    #[test]
    fn visionos_body_uses_aeri_locale_and_check_flags() {
        let body = visionos_body("dQw4w9WgXcQ", Some("vis123"));
        assert_eq!(body["videoId"], "dQw4w9WgXcQ");
        assert_eq!(body["contentCheckOk"], true);
        assert_eq!(body["racyCheckOk"], true);
        assert_eq!(body["context"]["client"]["clientName"], "VISIONOS");
        assert_eq!(body["context"]["client"]["hl"], "en");
        assert_eq!(body["context"]["client"]["gl"], "US");
        assert_eq!(body["context"]["client"]["visitorData"], "vis123");
    }

    #[test]
    fn extracts_visitor_data_safely() {
        assert_eq!(
            extract_visitor_data(r#"var x={"VISITOR_DATA":"Cgt123_abc%3D"};"#).as_deref(),
            Some("Cgt123_abc%3D")
        );
        assert_eq!(
            extract_visitor_data(r#"{"VISITOR_DATA":"has space"}"#),
            None
        );
        assert_eq!(extract_visitor_data(r#"{"VISITOR_DATA":""}"#), None);
    }

    #[tokio::test]
    async fn clear_visitor_invalidates_cached_visitor_immediately() {
        let cache = VisitorCache::default();
        let first = cache
            .get_or_fetch(async { Ok(Some("vis_old".to_owned())) })
            .await
            .unwrap();
        assert_eq!(first.as_deref(), Some("vis_old"));
        let hit = cache
            .get_or_fetch(async { Ok(Some("vis_new".to_owned())) })
            .await
            .unwrap();
        assert_eq!(hit.as_deref(), Some("vis_old"));

        cache.clear();
        let refreshed = cache
            .get_or_fetch(async { Ok(Some("vis_new".to_owned())) })
            .await
            .unwrap();
        assert_eq!(refreshed.as_deref(), Some("vis_new"));
    }

    #[test]
    fn expired_session_lease_degrades_download_auth_to_anonymous() {
        let mut sessions = crate::auth::SessionManager::default();
        sessions
            .activate("acc-expired", SystemTime::now() + Duration::from_secs(600))
            .unwrap();
        let lease = sessions.lease().unwrap();
        let client = crate::Client::new(crate::ClientConfig {
            base_url: "https://music.youtube.com".into(),
            context: crate::ClientContext {
                client_version: "1.20260707.12.00".into(),
                language: "en".into(),
                region: "US".into(),
                visitor_data: None,
            },
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        let auth = std::sync::Arc::new(
            crate::AuthenticatedClient::build_for_test(
                &client,
                lease,
                b"SAPISID=abc; SID=123",
                0,
                None,
            )
            .unwrap(),
        );
        assert!(usable_download_auth(Some(std::sync::Arc::clone(&auth)), "dQw4w9WgXcQ").is_some());

        sessions.sign_out();
        assert!(usable_download_auth(Some(auth), "dQw4w9WgXcQ").is_none());
    }
}
