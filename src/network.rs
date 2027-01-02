//! Configurable HTTP proxy and DNS-over-HTTPS (RFC 8484) support for streaming clients.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, Proxy, Url};

const DOH_MIME: &str = "application/dns-message";
const MAX_DOH_RESPONSE: usize = 64 * 1024;
const DOH_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_TTL_SECS: u64 = 30;
const MAX_TTL_SECS: u64 = 3600;
const MAX_CACHE_ENTRIES: usize = 256;
const MAX_NAME_POINTER_HOPS: usize = 16;

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const CLASS_IN: u16 = 1;

/// Built-in DNS-over-HTTPS providers with bootstrap IPs to avoid system DNS cycles.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DohProvider {
    Off,
    Cloudflare,
    Google,
    Quad9,
    Custom {
        url: String,
        bootstrap_ips: Vec<IpAddr>,
    },
}

impl DohProvider {
    fn endpoint(&self) -> Option<(String, Vec<IpAddr>)> {
        match self {
            Self::Off => None,
            Self::Cloudflare => Some((
                "https://cloudflare-dns.com/dns-query".into(),
                vec![
                    IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
                    IpAddr::V4(Ipv4Addr::new(1, 0, 0, 1)),
                ],
            )),
            Self::Google => Some((
                "https://dns.google/dns-query".into(),
                vec![
                    IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
                    IpAddr::V4(Ipv4Addr::new(8, 8, 4, 4)),
                ],
            )),
            Self::Quad9 => Some((
                "https://dns.quad9.net/dns-query".into(),
                vec![
                    IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9)),
                    IpAddr::V4(Ipv4Addr::new(149, 112, 112, 112)),
                ],
            )),
            Self::Custom { url, bootstrap_ips } => Some((url.clone(), bootstrap_ips.clone())),
        }
    }
}

/// Proxy mode for outbound YouTube and streaming HTTP requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    /// Respect OS/environment HTTP proxy variables (default).
    #[default]
    System,
    /// Connect directly without any proxy.
    Direct,
    /// Route all requests through the given HTTP, HTTPS, or SOCKS5 proxy URL.
    Custom(String),
}

/// Runtime network settings applied to shared streaming HTTP clients.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NetworkConfig {
    pub proxy: ProxyMode,
    pub doh: DohProvider,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            proxy: ProxyMode::System,
            doh: DohProvider::Off,
        }
    }
}

#[derive(Default)]
struct NetworkState {
    config: NetworkConfig,
    generation: u64,
    cached_client: Option<(u64, Client)>,
    cached_ipv6_client: Option<(u64, Client)>,
}

static NETWORK: RwLock<NetworkState> = RwLock::new(NetworkState {
    config: NetworkConfig {
        proxy: ProxyMode::System,
        doh: DohProvider::Off,
    },
    generation: 0,
    cached_client: None,
    cached_ipv6_client: None,
});

/// Updates the process-wide proxy/DoH settings. The next call to [`shared_client`]
/// rebuilds the HTTP client with the new configuration.
pub fn configure(config: NetworkConfig) -> Result<(), String> {
    if let ProxyMode::Custom(ref raw) = config.proxy {
        Proxy::all(raw).map_err(|e| format!("URL de proxy inválida: {e}"))?;
    }
    if let Some((ref url, _)) = config.doh.endpoint() {
        let parsed = Url::parse(url).map_err(|e| format!("URL de DoH inválida: {e}"))?;
        if parsed.scheme() != "https" || parsed.host_str().is_none() {
            return Err("el endpoint DoH debe usar HTTPS y un host válido".into());
        }
    }
    let mut state = NETWORK.write().unwrap_or_else(|e| e.into_inner());
    state.config = config;
    state.generation = state.generation.wrapping_add(1);
    state.cached_client = None;
    Ok(())
}

/// Drops the cached HTTP client so the next request opens fresh connections.
/// Call on network transitions (e.g. Wi-Fi <-> cellular) to avoid stalled sockets.
pub fn reset_clients() {
    let mut state = NETWORK.write().unwrap_or_else(|e| e.into_inner());
    state.generation = state.generation.wrapping_add(1);
    state.cached_client = None;
    state.cached_ipv6_client = None;
}

/// Returns the active [`NetworkConfig`].
pub fn current_config() -> NetworkConfig {
    NETWORK
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .config
        .clone()
}

/// Returns the shared streaming HTTP client configured with current proxy/DoH settings.
pub(crate) fn shared_client(user_agent: &str) -> Result<Client, reqwest::Error> {
    {
        let state = NETWORK.read().unwrap_or_else(|e| e.into_inner());
        if let Some((generation, client)) = &state.cached_client
            && *generation == state.generation
        {
            return Ok(client.clone());
        }
    }
    let (config, generation) = {
        let state = NETWORK.read().unwrap_or_else(|e| e.into_inner());
        (state.config.clone(), state.generation)
    };
    let client = build_client(user_agent, &config, false)?;
    let mut state = NETWORK.write().unwrap_or_else(|e| e.into_inner());
    if state.generation == generation {
        state.cached_client = Some((generation, client.clone()));
    }
    Ok(client)
}

/// Returns an IPv6-bound HTTP client sharing the active proxy/DoH config for `aeri`-style
/// IPv4 bot-check / HTTP 403 fallback.
pub(crate) fn ipv6_client(user_agent: &str) -> Result<Client, reqwest::Error> {
    {
        let state = NETWORK.read().unwrap_or_else(|e| e.into_inner());
        if let Some((generation, client)) = &state.cached_ipv6_client
            && *generation == state.generation
        {
            return Ok(client.clone());
        }
    }
    let (config, generation) = {
        let state = NETWORK.read().unwrap_or_else(|e| e.into_inner());
        (state.config.clone(), state.generation)
    };
    let client = build_client(user_agent, &config, true)?;
    let mut state = NETWORK.write().unwrap_or_else(|e| e.into_inner());
    if state.generation == generation {
        state.cached_ipv6_client = Some((generation, client.clone()));
    }
    Ok(client)
}

fn build_client(
    user_agent: &str,
    config: &NetworkConfig,
    force_ipv6: bool,
) -> Result<Client, reqwest::Error> {
    let mut builder = Client::builder()
        .user_agent(user_agent)
        .connect_timeout(Duration::from_secs(8))
        .read_timeout(Duration::from_secs(20))
        .tcp_keepalive(Duration::from_secs(30))
        .pool_max_idle_per_host(8)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    if force_ipv6 {
        builder = builder.local_address(IpAddr::V6(Ipv6Addr::UNSPECIFIED));
    }

    match &config.proxy {
        ProxyMode::System => {}
        ProxyMode::Direct => {
            builder = builder.no_proxy();
        }
        ProxyMode::Custom(url) => {
            if let Ok(proxy) = Proxy::all(url) {
                builder = builder.proxy(proxy);
            }
        }
    }

    if matches!(config.proxy, ProxyMode::Direct | ProxyMode::System)
        && let Some((endpoint, bootstrap_ips)) = config.doh.endpoint()
        && let Ok(resolver) = DohResolver::new(endpoint, bootstrap_ips)
    {
        builder = builder.dns_resolver(Arc::new(resolver));
    }

    builder.build()
}

struct CachedDns {
    addrs: Vec<IpAddr>,
    expires_at: Instant,
}

struct DohResolver {
    endpoint: Url,
    client: Client,
    cache: Arc<Mutex<HashMap<String, CachedDns>>>,
}

impl DohResolver {
    fn new(endpoint: String, bootstrap_ips: Vec<IpAddr>) -> Result<Self, reqwest::Error> {
        let parsed = Url::parse(&endpoint).expect("validated DoH URL");
        let mut builder = Client::builder()
            .connect_timeout(DOH_TIMEOUT)
            .timeout(DOH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(3))
            .no_proxy();
        if let Some(host) = parsed.host_str()
            && !bootstrap_ips.is_empty()
        {
            let port = parsed.port_or_known_default().unwrap_or(443);
            let addrs: Vec<SocketAddr> = bootstrap_ips
                .iter()
                .map(|ip| SocketAddr::new(*ip, port))
                .collect();
            builder = builder.resolve_to_addrs(host, &addrs);
        }
        Ok(Self {
            endpoint: parsed,
            client: builder.build()?,
            cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    async fn lookup(&self, host: &str) -> Result<Vec<IpAddr>, io::Error> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        let lower = host.to_ascii_lowercase();
        if lower == "localhost" || lower.ends_with(".local") {
            let addrs = tokio::net::lookup_host((host, 0))
                .await?
                .map(|s| s.ip())
                .collect::<Vec<_>>();
            return Ok(addrs);
        }
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get(&lower)
                && Instant::now() < entry.expires_at
                && !entry.addrs.is_empty()
            {
                return Ok(entry.addrs.clone());
            }
        }
        let (v4_res, v6_res) = tokio::join!(
            self.query_type(&lower, TYPE_A),
            self.query_type(&lower, TYPE_AAAA)
        );
        let mut addrs = Vec::new();
        let mut min_ttl = MAX_TTL_SECS;
        let mut last_err = None;
        for res in [v4_res, v6_res] {
            match res {
                Ok((ips, ttl)) => {
                    if !ips.is_empty() {
                        min_ttl = min_ttl.min(ttl);
                        addrs.extend(ips);
                    }
                }
                Err(err) => last_err = Some(err),
            }
        }
        if addrs.is_empty() {
            return Err(last_err.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "DoH no devolvió direcciones IP")
            }));
        }
        let ttl = Duration::from_secs(min_ttl.clamp(MIN_TTL_SECS, MAX_TTL_SECS));
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_CACHE_ENTRIES {
            let now = Instant::now();
            cache.retain(|_, v| now < v.expires_at);
            if cache.len() >= MAX_CACHE_ENTRIES
                && let Some(key) = cache.keys().next().cloned()
            {
                cache.remove(&key);
            }
        }
        cache.insert(
            lower,
            CachedDns {
                addrs: addrs.clone(),
                expires_at: Instant::now() + ttl,
            },
        );
        Ok(addrs)
    }

    async fn query_type(&self, host: &str, qtype: u16) -> Result<(Vec<IpAddr>, u64), io::Error> {
        let query = build_dns_query(host, qtype)?;
        let resp = self
            .client
            .post(self.endpoint.clone())
            .header("Accept", DOH_MIME)
            .header("Content-Type", DOH_MIME)
            .body(query)
            .send()
            .await
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("error DoH: {e}")))?;
        if !resp.status().is_success() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("DoH HTTP {}", resp.status()),
            ));
        }
        let body = resp
            .bytes()
            .await
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("error cuerpo DoH: {e}")))?;
        if body.len() > MAX_DOH_RESPONSE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "respuesta DoH demasiado grande",
            ));
        }
        parse_dns_response(&body, qtype)
    }
}

impl Resolve for DohResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let endpoint = self.endpoint.clone();
        let client = self.client.clone();
        let cache = Arc::clone(&self.cache);
        let snapshot = {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(&host.to_ascii_lowercase()).and_then(|entry| {
                (Instant::now() < entry.expires_at && !entry.addrs.is_empty())
                    .then(|| entry.addrs.clone())
            })
        };
        if let Some(ips) = snapshot {
            let iter: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            return Box::pin(async move { Ok(iter) });
        }
        Box::pin(async move {
            let shared = DohResolver {
                endpoint,
                client,
                cache,
            };
            let ips = shared
                .lookup(&host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(iter)
        })
    }
}

fn build_dns_query(host: &str, qtype: u16) -> Result<Vec<u8>, io::Error> {
    let mut packet = Vec::with_capacity(64);
    // Header: ID=0 (RFC 8484), QR=0, RD=1, QDCOUNT=1.
    packet.extend_from_slice(&[
        0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]);
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "nombre DNS inválido",
            ));
        }
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&qtype.to_be_bytes());
    packet.extend_from_slice(&CLASS_IN.to_be_bytes());
    Ok(packet)
}

fn skip_dns_name(packet: &[u8], mut offset: usize) -> Result<usize, io::Error> {
    let mut hops = 0usize;
    loop {
        if offset >= packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "nombre DNS truncado",
            ));
        }
        let len = packet[offset];
        if len == 0 {
            return Ok(offset + 1);
        }
        if len & 0xC0 == 0xC0 {
            if offset + 1 >= packet.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "puntero DNS truncado",
                ));
            }
            hops += 1;
            if hops > MAX_NAME_POINTER_HOPS {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "ciclo DNS"));
            }
            return Ok(offset + 2);
        }
        if len & 0xC0 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "etiqueta DNS inválida",
            ));
        }
        offset += 1 + usize::from(len);
    }
}

fn parse_dns_response(packet: &[u8], expected_type: u16) -> Result<(Vec<IpAddr>, u64), io::Error> {
    if packet.len() < 12 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "respuesta DNS corta",
        ));
    }
    let rcode = packet[3] & 0x0F;
    if rcode != 0 {
        return Ok((Vec::new(), MIN_TTL_SECS));
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let mut offset = 12usize;
    for _ in 0..qdcount {
        offset = skip_dns_name(packet, offset)?;
        if offset + 4 > packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pregunta DNS truncada",
            ));
        }
        offset += 4;
    }
    let mut ips = Vec::new();
    let mut min_ttl = MAX_TTL_SECS;
    for _ in 0..ancount {
        offset = skip_dns_name(packet, offset)?;
        if offset + 10 > packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "registro DNS truncado",
            ));
        }
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let rclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        let ttl = u32::from_be_bytes([
            packet[offset + 4],
            packet[offset + 5],
            packet[offset + 6],
            packet[offset + 7],
        ]) as u64;
        let rdlength = u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]) as usize;
        offset += 10;
        if offset + rdlength > packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "rdata DNS truncado",
            ));
        }
        let rdata = &packet[offset..offset + rdlength];
        offset += rdlength;
        if rclass != CLASS_IN || rtype != expected_type {
            continue;
        }
        match (rtype, rdlength) {
            (TYPE_A, 4) => {
                ips.push(IpAddr::V4(Ipv4Addr::new(
                    rdata[0], rdata[1], rdata[2], rdata[3],
                )));
                min_ttl = min_ttl.min(ttl);
            }
            (TYPE_AAAA, 16) => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(rdata);
                ips.push(IpAddr::V6(Ipv6Addr::from(octets)));
                min_ttl = min_ttl.min(ttl);
            }
            _ => {}
        }
    }
    Ok((ips, min_ttl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_dns_a_and_aaaa_packets() {
        let query = build_dns_query("music.youtube.com", TYPE_A).unwrap();
        assert_eq!(&query[0..2], &[0, 0]);
        assert!(query.ends_with(&[0, 0, 1, 0, 1]));

        let mut resp = query.clone();
        resp[2] = 0x81;
        resp[3] = 0x80;
        resp[7] = 1; // ANCOUNT = 1
        // Pointer to offset 12, TYPE_A, CLASS_IN, TTL=120, RDLEN=4, 142.250.72.14
        resp.extend_from_slice(&[
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x78, 0x00, 0x04, 142, 250, 72,
            14,
        ]);
        let (ips, ttl) = parse_dns_response(&resp, TYPE_A).unwrap();
        assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(142, 250, 72, 14))]);
        assert_eq!(ttl, 120);
    }

    #[test]
    fn validates_doh_and_proxy_configuration() {
        assert!(
            configure(NetworkConfig {
                proxy: ProxyMode::System,
                doh: DohProvider::Custom {
                    url: "http://insecure.example/dns-query".into(),
                    bootstrap_ips: vec![],
                },
            })
            .is_err()
        );
        configure(NetworkConfig::default()).unwrap();
    }

    #[test]
    fn shared_doh_cache_persists_across_resolver_clones() {
        let cache = Arc::new(Mutex::new(HashMap::new()));
        let key = "music.youtube.com".to_owned();
        let ip = IpAddr::V4(Ipv4Addr::new(142, 250, 72, 14));
        cache.lock().unwrap().insert(
            key.clone(),
            CachedDns {
                addrs: vec![ip],
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
        let view = Arc::clone(&cache);
        let hit = view
            .lock()
            .unwrap()
            .get(&key)
            .filter(|e| Instant::now() < e.expires_at)
            .map(|e| e.addrs.clone());
        assert_eq!(hit, Some(vec![ip]));
    }
}
