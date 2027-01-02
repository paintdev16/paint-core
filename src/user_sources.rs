//! Opt-in user-configured HTTP audio sources (add-ons) matching `grapedjuice/aeri`'s
//! `src/sources.rs` JSON contract and SSRF security model.
//!
//! No sources are built in or enabled by default. Each source exposes:
//! - `{base}/manifest.json`
//! - `{base}/search?q=<title> <artist>`
//! - `{base}/stream/<id>` (plain audio URL or `"manifest":"dash"` MPD URL)
//!
//! URLs may hold private tokens, so `Debug` redacts them and errors only reference
//! source names.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::CONTENT_LENGTH;
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Track;

const BODY_CAP: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
const MAX_CANDIDATES: usize = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const COOL_OFF: Duration = Duration::from_secs(60);
const DECLINED_FOR: Duration = Duration::from_secs(10 * 60);
const DURATION_TOLERANCE_SECS: i64 = 3;

/// One user-configured external audio source.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSource {
    /// Base URL without `/manifest.json`. Redacted from `Debug` and error messages.
    pub url: String,
    pub name: String,
    pub id: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allow_downloads: bool,
}

impl UserSource {
    pub fn host(&self) -> String {
        Url::parse(&self.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

impl std::fmt::Debug for UserSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserSource")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("host", &self.host())
            .field("enabled", &self.enabled)
            .field("allow_downloads", &self.allow_downloads)
            .finish()
    }
}

/// Resolved audio stream returned by a user source.
#[cfg(feature = "native-youtube")]
pub(crate) enum FoundUserStream {
    File {
        url: Url,
        length: usize,
        duration: Option<Duration>,
        client: Client,
    },
    Dash {
        manifest: crate::dash_audio::DashManifest,
        track: std::sync::Arc<crate::dash_audio::DashTrack>,
        duration: Duration,
        local: bool,
        client: Client,
    },
}

#[derive(Default)]
struct Registry {
    enabled: bool,
    sources: Vec<UserSource>,
}

static REGISTRY: RwLock<Registry> = RwLock::new(Registry {
    enabled: false,
    sources: Vec::new(),
});

static COOLDOWNS: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Replaces the active list of user sources (opt-in; disabled by default).
pub fn configure(enabled: bool, sources: Vec<UserSource>) {
    let mut reg = REGISTRY.write().unwrap_or_else(|e| e.into_inner());
    reg.enabled = enabled;
    reg.sources = sources;
}

/// Returns a redacted snapshot of the configured sources.
pub fn list() -> (bool, Vec<UserSource>) {
    let reg = REGISTRY.read().unwrap_or_else(|e| e.into_inner());
    (reg.enabled, reg.sources.clone())
}

pub fn has_enabled() -> bool {
    let reg = REGISTRY.read().unwrap_or_else(|e| e.into_inner());
    reg.enabled && reg.sources.iter().any(|s| s.enabled)
}

fn is_cooling_down(id: &str) -> bool {
    let now = Instant::now();
    let mut map = COOLDOWNS.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, until| *until > now);
    map.contains_key(id)
}

fn cool_down(id: &str, duration: Duration) {
    COOLDOWNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_owned(), Instant::now() + duration);
}

fn is_local_host_name(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "localhost" || h.ends_with(".local")
}

fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_unspecified()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|m| is_disallowed_ip(IpAddr::V4(m)))
        }
    }
}

fn is_private_or_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unique_local()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|m| is_private_or_loopback(IpAddr::V4(m)))
        }
    }
}

/// Validates a URL against SSRF policy.
///
/// - Only `http` and `https` without embedded credentials are accepted.
/// - Plain `http` is allowed solely for loopback/private RFC1918/`.local` hosts.
/// - Internet sources (`allow_local == false`) may never point to loopback, private,
///   or `.local` addresses.
/// - Link-local, unspecified, multicast, and broadcast addresses are always blocked.
pub fn may_fetch_url(url: &Url, allow_local: bool) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let scheme = url.scheme();
    if scheme != "https" && scheme != "http" {
        return false;
    }
    let trimmed = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        if is_disallowed_ip(ip) {
            return false;
        }
        let local = is_private_or_loopback(ip);
        if scheme == "http" && !local {
            return false;
        }
        if !allow_local && local {
            return false;
        }
        return true;
    }
    let local_name = is_local_host_name(trimmed);
    if scheme == "http" && !local_name {
        return false;
    }
    if !allow_local && local_name {
        return false;
    }
    true
}

fn is_source_base_local(base: &Url) -> bool {
    let Some(host) = base.host_str() else {
        return false;
    };
    let trimmed = host.trim_matches(|c| c == '[' || c == ']');
    trimmed
        .parse::<IpAddr>()
        .map(is_private_or_loopback)
        .unwrap_or_else(|_| is_local_host_name(trimmed))
}

fn norm(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Checks whether a source candidate matches the requested YouTube Music track.
pub(crate) fn matches_track(
    track: &Track,
    cand_title: &str,
    cand_artist: &str,
    cand_duration_secs: Option<u32>,
) -> bool {
    let want_title = norm(&track.title);
    let got_title = norm(cand_title);
    if want_title.is_empty() || got_title.is_empty() {
        return false;
    }
    let title_ok = got_title == want_title
        || got_title.starts_with(&want_title)
        || want_title.starts_with(&got_title);
    if !title_ok {
        return false;
    }
    let want_artist = norm(&track.artists.join(" "));
    if !want_artist.is_empty() {
        let got_artist = norm(cand_artist);
        let artist_ok = got_artist == want_artist
            || (!got_artist.is_empty() && want_artist.contains(&got_artist))
            || got_artist.contains(&want_artist)
            || want_artist
                .split(' ')
                .filter(|t| t.len() >= 3)
                .any(|tok| got_artist.contains(tok));
        if !artist_ok {
            return false;
        }
    }
    if let (Some(want_d), Some(got_d)) = (track.duration_seconds, cand_duration_secs)
        && want_d > 0
        && got_d > 0
    {
        return (i64::from(want_d) - i64::from(got_d)).abs() <= DURATION_TOLERANCE_SECS;
    }
    true
}

/// Redacted summary returned after validating `{base}/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbedManifest {
    pub id: String,
    pub name: String,
    pub host: String,
}

fn is_ip_allowed(ip: IpAddr, allow_local: bool) -> bool {
    if is_disallowed_ip(ip) {
        return false;
    }
    let local = is_private_or_loopback(ip);
    allow_local || !local
}

fn filter_resolved_ips(
    addrs: impl IntoIterator<Item = SocketAddr>,
    allow_local: bool,
) -> Vec<SocketAddr> {
    addrs
        .into_iter()
        .filter(|addr| is_ip_allowed(addr.ip(), allow_local))
        .collect()
}

/// DNS resolver pinned to SSRF-validated IP addresses to prevent DNS rebinding.
struct SafeDnsResolver {
    allow_local: bool,
}

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let allow_local = self.allow_local;
        Box::pin(async move {
            let trimmed = host.trim_matches(|c| c == '[' || c == ']');
            if let Ok(ip) = trimmed.parse::<IpAddr>() {
                if !is_ip_allowed(ip, allow_local) {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "dirección de red no permitida",
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }
            if !allow_local && is_local_host_name(trimmed) {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "host local no permitido para una fuente externa",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let resolved = tokio::net::lookup_host((trimmed, 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let allowed = filter_resolved_ips(resolved, allow_local);
            if allowed.is_empty() {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "el dominio resolvió únicamente direcciones no permitidas",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: Addrs = Box::new(allowed.into_iter());
            Ok(addrs)
        })
    }
}

pub(crate) fn is_source_url_allowed(raw: &str) -> bool {
    let trimmed = raw.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/manifest.json").unwrap_or(trimmed);
    let Ok(base) = Url::parse(trimmed) else {
        return false;
    };
    may_fetch_url(&base, is_source_base_local(&base))
}

fn sanitize_source_id(raw: &str, fallback_host: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(48)
        .collect();
    if !cleaned.is_empty() {
        return cleaned;
    }
    fallback_host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(48)
        .collect()
}

/// Validates a user source URL and fetches `{base}/manifest.json` using SSRF-safe DNS
/// pinning, returning a redacted summary without exposing any embedded tokens.
pub async fn probe_manifest(raw_url: &str) -> Result<ProbedManifest, String> {
    let trimmed = raw_url.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/manifest.json").unwrap_or(trimmed);
    let base = Url::parse(trimmed).map_err(|_| "URL de fuente inválida".to_owned())?;
    let local = is_source_base_local(&base);
    if !may_fetch_url(&base, local) {
        return Err("la URL de la fuente no cumple la política de red segura".into());
    }
    let host = base.host_str().unwrap_or_default().to_owned();
    let manifest_url = Url::parse(&format!(
        "{}/manifest.json",
        base.as_str().trim_end_matches('/')
    ))
    .map_err(|_| "URL de manifest inválida".to_owned())?;
    let client = build_client(local)?;
    let manifest = get_json_bounded(&client, manifest_url, local)
        .await
        .map_err(|(msg, _)| format!("no se pudo leer manifest.json: {msg}"))?;
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(64).collect::<String>())
        .unwrap_or_else(|| host.clone());
    let raw_id = manifest.get("id").and_then(Value::as_str).unwrap_or(&name);
    let id = sanitize_source_id(raw_id, &host);
    if id.is_empty() {
        return Err("el manifiesto no tiene un identificador válido".into());
    }
    Ok(ProbedManifest { id, name, host })
}

fn build_client(local: bool) -> Result<Client, String> {
    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SafeDnsResolver { allow_local: local }));
    if local {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|e| e.to_string())
}

async fn get_json_bounded(
    client: &Client,
    mut url: Url,
    allow_local: bool,
) -> Result<Value, (String, Option<StatusCode>)> {
    let mut hops = 0usize;
    let mut resp = loop {
        if !may_fetch_url(&url, allow_local) {
            return Err(("dirección no permitida".into(), None));
        }
        let resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| (e.without_url().to_string(), None))?;
        if resp.status().is_redirection() && hops < MAX_REDIRECTS {
            let next = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|loc| url.join(loc).ok())
                .ok_or_else(|| ("redirección inválida".into(), None))?;
            url = next;
            hops += 1;
            continue;
        }
        break resp;
    };
    let status = resp.status();
    if !status.is_success() {
        return Err((format!("HTTP {status}"), Some(status)));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| (e.without_url().to_string(), None))?
    {
        if buf.len().saturating_add(chunk.len()) > BODY_CAP {
            return Err(("respuesta demasiado grande".into(), None));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| ("JSON inválido".into(), None))
}

#[cfg(feature = "native-youtube")]
async fn probe_content_length(
    client: &Client,
    mut url: Url,
    allow_local: bool,
) -> Result<(Url, usize), String> {
    let mut hops = 0usize;
    loop {
        if !may_fetch_url(&url, allow_local) {
            return Err("dirección de audio no permitida".into());
        }
        let resp = client
            .head(url.clone())
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if resp.status().is_redirection() && hops < MAX_REDIRECTS {
            url = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|loc| url.join(loc).ok())
                .ok_or_else(|| "redirección de audio inválida".to_owned())?;
            hops += 1;
            continue;
        }
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let len = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0 && n <= 2 * 1024 * 1024 * 1024)
            .ok_or_else(|| "la fuente no informa content-length válido".to_owned())?;
        return Ok((url, len));
    }
}

/// Queries enabled user sources for `track` and returns the first validated stream
/// (plain audio file or static DASH/FLAC manifest), or `None` when no source matches.
#[cfg(feature = "native-youtube")]
pub(crate) async fn find_stream_for_track(track: &Track) -> Option<FoundUserStream> {
    let sources: Vec<UserSource> = {
        let reg = REGISTRY.read().unwrap_or_else(|e| e.into_inner());
        if !reg.enabled {
            return None;
        }
        reg.sources.iter().filter(|s| s.enabled).cloned().collect()
    };
    let query = match track.artists.first().map(String::as_str) {
        Some(artist) if !artist.trim().is_empty() => format!("{} {}", track.title, artist),
        _ => track.title.clone(),
    };
    for source in sources {
        if is_cooling_down(&source.id) {
            continue;
        }
        let Ok(base) = Url::parse(source.url.trim_end_matches('/')) else {
            continue;
        };
        let local = is_source_base_local(&base);
        if !may_fetch_url(&base, local) {
            continue;
        }
        let Ok(client) = build_client(local) else {
            continue;
        };
        let Ok(mut search_url) =
            Url::parse(&format!("{}/search", source.url.trim_end_matches('/')))
        else {
            continue;
        };
        search_url.query_pairs_mut().append_pair("q", &query);
        let search = match get_json_bounded(&client, search_url, local).await {
            Ok(val) => val,
            Err((_, Some(StatusCode::TOO_MANY_REQUESTS))) => {
                cool_down(&source.id, DECLINED_FOR);
                continue;
            }
            Err(_) => {
                cool_down(&source.id, COOL_OFF);
                continue;
            }
        };
        let items = search
            .as_array()
            .or_else(|| search.get("results").and_then(Value::as_array))
            .or_else(|| search.get("tracks").and_then(Value::as_array))
            .cloned()
            .unwrap_or_default();
        let candidates: Vec<(String, Option<u32>)> = items
            .into_iter()
            .filter_map(|item| {
                let id = item.get("id").and_then(Value::as_str)?.to_owned();
                let title = item.get("title").and_then(Value::as_str)?;
                let artist = item
                    .get("artist")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let dur = item
                    .get("duration")
                    .and_then(Value::as_u64)
                    .and_then(|d| u32::try_from(d).ok());
                matches_track(track, title, artist, dur).then_some((id, dur))
            })
            .take(MAX_CANDIDATES)
            .collect();
        for (cand_id, dur) in candidates {
            let Ok(stream_url) = Url::parse(&format!(
                "{}/stream/{}",
                source.url.trim_end_matches('/'),
                cand_id
            )) else {
                continue;
            };
            let Ok(info) = get_json_bounded(&client, stream_url, local).await else {
                continue;
            };
            let Some(raw_url) = info.get("url").and_then(Value::as_str) else {
                continue;
            };
            let Ok(target_url) = Url::parse(raw_url) else {
                continue;
            };
            if !may_fetch_url(&target_url, local) {
                continue;
            }
            let is_dash = info
                .get("manifest")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case("dash"));
            if is_dash {
                let Ok(mpd_bytes) =
                    crate::dash_audio::fetch_bounded(&client, target_url.clone(), BODY_CAP, local)
                        .await
                else {
                    continue;
                };
                let Ok(mpd_xml) = String::from_utf8(mpd_bytes) else {
                    continue;
                };
                let Ok(manifest) = crate::dash_audio::parse_manifest(&mpd_xml, &target_url, &|u| {
                    may_fetch_url(u, local)
                }) else {
                    continue;
                };
                let Ok(init_bytes) = crate::dash_audio::fetch_bounded(
                    &client,
                    manifest.init.clone(),
                    crate::dash_audio::MAX_INIT_BYTES,
                    local,
                )
                .await
                else {
                    continue;
                };
                let Ok(track_info) = crate::dash_audio::DashTrack::from_init(&init_bytes) else {
                    continue;
                };
                let Ok(duration) = manifest.duration(&track_info) else {
                    continue;
                };
                return Some(FoundUserStream::Dash {
                    manifest,
                    track: std::sync::Arc::new(track_info),
                    duration,
                    local,
                    client,
                });
            }
            let Ok((final_url, length)) = probe_content_length(&client, target_url, local).await
            else {
                continue;
            };
            return Some(FoundUserStream::File {
                url: final_url,
                length,
                duration: dur.map(|s| Duration::from_secs(u64::from(s))),
                client,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secret_token_url_from_debug_output() {
        let src = UserSource {
            url: "https://addon.example.com/secret-token-123".into(),
            name: "Mi Fuente".into(),
            id: "addon-1".into(),
            enabled: true,
            allow_downloads: false,
        };
        let dbg = format!("{src:?}");
        assert!(!dbg.contains("secret-token-123"));
        assert!(dbg.contains("addon.example.com"));
        assert!(dbg.contains("Mi Fuente"));
    }

    #[test]
    fn enforces_ssrf_url_policy() {
        // Internet source: https public allowed; loopback/private/http/link-local/creds denied.
        assert!(may_fetch_url(
            &Url::parse("https://cdn.example.com/a.flac").unwrap(),
            false
        ));
        assert!(!may_fetch_url(
            &Url::parse("http://cdn.example.com/a.flac").unwrap(),
            false
        ));
        assert!(!may_fetch_url(
            &Url::parse("https://127.0.0.1/a.flac").unwrap(),
            false
        ));
        assert!(!may_fetch_url(
            &Url::parse("https://192.168.1.5/a.flac").unwrap(),
            false
        ));
        assert!(!may_fetch_url(
            &Url::parse("https://foo.local/a.flac").unwrap(),
            false
        ));
        assert!(!may_fetch_url(
            &Url::parse("https://user:pass@cdn.example.com/a").unwrap(),
            false
        ));

        // Local source: http private/loopback/.local allowed; link-local & http public denied.
        assert!(may_fetch_url(
            &Url::parse("http://127.0.0.1:8080/a.flac").unwrap(),
            true
        ));
        assert!(may_fetch_url(
            &Url::parse("http://192.168.1.20/a.flac").unwrap(),
            true
        ));
        assert!(may_fetch_url(
            &Url::parse("http://nas.local/a.flac").unwrap(),
            true
        ));
        assert!(!may_fetch_url(
            &Url::parse("http://169.254.169.254/latest").unwrap(),
            true
        ));
        assert!(!may_fetch_url(
            &Url::parse("http://cdn.example.com/a.flac").unwrap(),
            true
        ));
        assert!(!may_fetch_url(
            &Url::parse("file:///etc/passwd").unwrap(),
            true
        ));
    }

    #[test]
    fn matches_tracks_by_normalized_title_artist_and_duration() {
        let track = Track {
            video_id: "dQw4w9WgXcQ".into(),
            title: "Never Gonna Give You Up".into(),
            artists: vec!["Rick Astley".into()],
            album_title: None,
            duration_seconds: Some(213),
            thumbnails: Vec::new(),
            suggestion_details: None,
        };
        assert!(matches_track(
            &track,
            "never gonna give you up!",
            "Rick Astley",
            Some(214)
        ));
        assert!(!matches_track(
            &track,
            "Never Gonna Give You Up",
            "Rick Astley",
            Some(240)
        ));
        assert!(!matches_track(
            &track,
            "Other Song",
            "Rick Astley",
            Some(213)
        ));
        assert!(!matches_track(
            &track,
            "Never Gonna Give You Up",
            "Cover Band",
            Some(213)
        ));
    }

    #[test]
    fn filters_dns_resolved_ips_against_ssrf_and_rebinding() {
        let public = SocketAddr::new(IpAddr::from([93, 184, 216, 34]), 443);
        let loopback = SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 443);
        let private = SocketAddr::new(IpAddr::from([192, 168, 1, 10]), 443);
        let link_local = SocketAddr::new(IpAddr::from([169, 254, 169, 254]), 80);
        let v6_loopback = SocketAddr::new("::1".parse().unwrap(), 443);

        let internet =
            filter_resolved_ips([public, loopback, private, link_local, v6_loopback], false);
        assert_eq!(internet, vec![public]);

        let local = filter_resolved_ips([public, loopback, private, link_local, v6_loopback], true);
        assert_eq!(local, vec![public, loopback, private, v6_loopback]);
    }

    #[tokio::test]
    async fn probes_valid_manifest_json_and_redacts_url() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token-abc/manifest.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "My.Addon",
                "name": "Fuente Local"
            })))
            .mount(&server)
            .await;
        let probed = probe_manifest(&format!("{}/token-abc/", server.uri()))
            .await
            .expect("manifest probe should succeed");
        assert_eq!(probed.id, "my-addon");
        assert_eq!(probed.name, "Fuente Local");
        assert!(!format!("{probed:?}").contains("token-abc"));
    }
}
