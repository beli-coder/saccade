//! Guarded HTTP access for the research tools.
//!
//! Every request goes through the same checks: http(s) only, no userinfo, the
//! hostname must resolve exclusively to public addresses, each redirect hop is
//! re-validated, the resolved address is pinned for the connection (no DNS
//! rebinding), responses are size-capped, and outbound requests are spaced by
//! `research.min_interval_ms`.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::Mutex;

use super::extract::url_safety_error;
use crate::config::ResearchConfig;

const MAX_REDIRECTS: usize = 4;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

static THROTTLE: std::sync::OnceLock<Mutex<Option<Instant>>> = std::sync::OnceLock::new();

/// Accumulated time this process spent waiting on external network I/O
/// (DNS, connect/TLS, send, body read, rate-limit spacing). Read/take it to
/// separate `external_wait_ms` from local harness time.
static EXTERNAL_WAIT_US: AtomicU64 = AtomicU64::new(0);

pub fn take_external_wait_us() -> u64 {
    EXTERNAL_WAIT_US.swap(0, Ordering::Relaxed)
}

fn add_external_wait(since: Instant) {
    EXTERNAL_WAIT_US.fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Ensure at least `min_interval_ms` between outbound research requests.
pub async fn throttle(min_interval_ms: u64) {
    let lock = THROTTLE.get_or_init(|| Mutex::new(None));
    let mut last = lock.lock().await;
    if let Some(prev) = *last {
        let min = Duration::from_millis(min_interval_ms);
        let elapsed = prev.elapsed();
        if elapsed < min {
            tokio::time::sleep(min - elapsed).await;
        }
    }
    *last = Some(Instant::now());
}

#[derive(Clone)]
pub struct Fetched {
    pub final_url: String,
    pub content_type: String,
    pub body: String,
}

// ---------------------------------------------------------------------------
// In-memory response cache (recent normalized queries, TTL by freshness)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CacheEntry {
    fetched: Fetched,
    stored: Instant,
    ttl: Duration,
}

static RESPONSE_CACHE: std::sync::OnceLock<StdMutex<HashMap<String, CacheEntry>>> =
    std::sync::OnceLock::new();
const CACHE_MAX_ENTRIES: usize = 64;

/// Drop every cached research response (tests, or when the user changes
/// research settings).
pub fn clear_response_cache() {
    if let Some(c) = RESPONSE_CACHE.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push(h * 16 + l);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Cache TTL for one URL (its query is percent-decoded and inspected):
/// - `None`: never cache or serve a stale copy for live/breaking requests
///   ("right now", "breaking", "just now", "live update", ...).
/// - 30 s: news / current-events / volatile queries ("news", "today", "latest",
///   "weather", "score", "price", "current", ...).
/// - 5 min: everything else (stable reference queries).
pub fn cache_ttl(url: &str) -> Option<Duration> {
    let text = percent_decode(url).to_ascii_lowercase();
    const NO_CACHE: [&str; 10] = [
        "right now",
        "right this",
        "breaking",
        "just now",
        "at the moment",
        "this minute",
        "right away",
        "real-time",
        "realtime",
        "live update",
    ];
    if NO_CACHE.iter().any(|k| text.contains(k)) {
        return None;
    }
    const FRESH: [&str; 19] = [
        "news",
        "today",
        "tonight",
        "latest",
        "current",
        "currently",
        "weather",
        "forecast",
        "temperature",
        "score",
        "stock",
        "price",
        "exchange rate",
        "update",
        "election",
        "this week",
        "this morning",
        "recent",
        " now ",
    ];
    if FRESH.iter().any(|k| text.contains(k)) {
        return Some(Duration::from_secs(30));
    }
    Some(Duration::from_secs(300))
}

fn cache_lookup(key: &str) -> Option<Fetched> {
    let cache = RESPONSE_CACHE.get()?;
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    match map.get(key) {
        Some(entry) if entry.stored.elapsed() < entry.ttl => Some(entry.fetched.clone()),
        Some(_) => {
            map.remove(key);
            None
        }
        None => None,
    }
}

fn cache_store(key: String, fetched: Fetched, ttl: Duration) {
    let cache = RESPONSE_CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, e| e.stored.elapsed() < e.ttl);
    if map.len() >= CACHE_MAX_ENTRIES {
        if let Some(oldest) = map.iter().min_by_key(|(_, e)| e.stored).map(|(k, _)| k.clone()) {
            map.remove(&oldest);
        }
    }
    map.insert(
        key,
        CacheEntry { fetched, stored: Instant::now(), ttl },
    );
}

/// Pooled reqwest client pinned to one resolved origin. Reused across calls so
/// TLS sessions and HTTP keep-alive/HTTP2 connections stay warm, while the
/// per-request DNS pin still prevents rebinding.
fn pooled_client(host: &str, port: u16, ip: IpAddr, cfg: &ResearchConfig) -> Result<reqwest::Client, String> {
    static CLIENTS: std::sync::OnceLock<StdMutex<HashMap<String, reqwest::Client>>> =
        std::sync::OnceLock::new();
    let ua = user_agent(cfg);
    let timeout = Duration::from_secs(cfg.request_timeout_s.max(5) as u64);
    let key = format!("{host}|{port}|{ip}|{}|{}", timeout.as_secs(), ua);
    let clients = CLIENTS.get_or_init(|| StdMutex::new(HashMap::new()));
    if let Some(c) = clients.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(c.clone());
    }
    crate::ensure_tls_provider();
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(timeout)
        .user_agent(&ua)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve(host, SocketAddr::new(ip, port))
        .tcp_nodelay(true)
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(4)
        .build()
        .map_err(|e| format!("HTTP client: {e}"))?;
    clients.lock().unwrap_or_else(|e| e.into_inner()).insert(key, client.clone());
    Ok(client)
}

fn user_agent(cfg: &ResearchConfig) -> String {
    let contact = cfg.user_agent_contact.trim();
    if contact.is_empty() {
        format!("Saccade/{} (local research assistant)", crate::APP_VERSION)
    } else {
        format!("Saccade/{} (local research assistant; contact: {contact})", crate::APP_VERSION)
    }
}

async fn resolve_public(host: &str, port: u16) -> Result<IpAddr, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return if super::extract::is_public_ip(ip) {
            Ok(ip)
        } else {
            Err(format!("{host} is not a public address"))
        };
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("could not resolve {host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("{host} did not resolve to any address"));
    }
    if addrs.iter().any(|a| !super::extract::is_public_ip(a.ip())) {
        return Err(format!("{host} resolves to a private or local address; refusing to fetch"));
    }
    Ok(addrs[0].ip())
}

/// The SearXNG endpoint is typed into Settings by the user (never proposed by
/// the model), so it may live on a tailnet/Tailscale (100.64/10), LAN or
/// loopback address — e.g. `http://localhost:8888` or a Tailscale Serve URL.
/// Only that exact scheme://host:port origin gets the exemption; every other
/// request (model-supplied webpages, provider APIs, redirect targets) must
/// still resolve to public addresses.
fn trusted_searxng_origin(cfg: &ResearchConfig) -> Option<reqwest::Url> {
    let raw = cfg.searxng_url.trim();
    if raw.is_empty() {
        return None;
    }
    let u = reqwest::Url::parse(raw).ok()?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return None;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return None;
    }
    if u.host_str().map(str::is_empty).unwrap_or(true) {
        return None;
    }
    Some(u)
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Resolve a host for a trusted (user-configured) endpoint without the
/// public-address requirement. DNS rebinding is still handled by pinning the
/// resolved address for the connection.
async fn resolve_trusted(host: &str, port: u16) -> Result<IpAddr, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("could not resolve {host}: {e}"))?
        .collect();
    addrs
        .first()
        .map(|a| a.ip())
        .ok_or_else(|| format!("{host} did not resolve to any address"))
}

/// Providers with a documented slower request cadence (arXiv asks for ~3 s).
fn host_min_interval(host: &str) -> u64 {
    if host == "arxiv.org" || host.ends_with(".arxiv.org") {
        3000
    } else {
        0
    }
}

/// Fetch a URL with the research safety rules. `accept` sets the Accept header.
pub async fn safe_get(cfg: &ResearchConfig, url: &str, accept: &str) -> Result<Fetched, String> {
    let mut current = url.trim().to_string();
    // Hop-0 cache: a fresh hit returns in microseconds without any network I/O.
    if cache_ttl(&current).is_some() {
        let key = format!("{accept}|{current}");
        if let Some(hit) = cache_lookup(&key) {
            return Ok(hit);
        }
    }
    let mut rate_limit_retries = 0u8;
    let trusted_origin = trusted_searxng_origin(cfg);
    for hop in 0..=MAX_REDIRECTS {
        let parsed = reqwest::Url::parse(&current).map_err(|e| format!("invalid URL: {e}"))?;
        let trusted = trusted_origin
            .as_ref()
            .map(|o| same_origin(&parsed, o))
            .unwrap_or(false);
        if !trusted {
            if let Some(reason) = url_safety_error(&current) {
                return Err(format!("Refused to fetch {current}: {reason}"));
            }
        }
        let host = parsed.host_str().ok_or("URL has no host")?.to_string();
        let port = parsed.port_or_known_default().unwrap_or(443);
        let t_resolve = Instant::now();
        let ip = if trusted {
            resolve_trusted(&host, port).await?
        } else {
            resolve_public(&host, port).await?
        };
        add_external_wait(t_resolve);

        let t_throttle = Instant::now();
        throttle(cfg.min_interval_ms.max(host_min_interval(&host))).await;
        add_external_wait(t_throttle);
        // Pooled client: reuses the keep-alive/HTTP2 connection and TLS session
        // for this pinned origin instead of building a fresh client per request.
        let client = pooled_client(&host, port, ip, cfg)?;
        let t_send = Instant::now();
        let resp = client
            .get(parsed.clone())
            .header(reqwest::header::ACCEPT, accept)
            .send()
            .await
            .map_err(|e| describe_transport_error(&host, e))?;
        add_external_wait(t_send);

        let status = resp.status();
        if status.is_redirection() {
            if hop == MAX_REDIRECTS {
                return Err(format!("too many redirects fetching {url}"));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("redirect without a Location header")?;
            let next = parsed.join(loc).map_err(|e| format!("bad redirect target: {e}"))?;
            current = next.to_string();
            continue;
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        {
            let retry = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let wait = retry
                .as_deref()
                .and_then(|r| r.trim().parse::<u64>().ok())
                .map(|secs| Duration::from_secs(secs.min(15)))
                .unwrap_or(Duration::from_secs(3));
            if rate_limit_retries == 0 && hop < MAX_REDIRECTS && wait <= Duration::from_secs(15) {
                // One polite retry after the requested wait; never a retry loop.
                rate_limit_retries += 1;
                let t_wait = Instant::now();
                tokio::time::sleep(wait).await;
                add_external_wait(t_wait);
                continue;
            }
            return Err(match retry {
                Some(r) => format!("HTTP {} rate limit; Retry-After: {r}", status.as_u16()),
                None => format!("HTTP {} rate limit; slow down and try again later", status.as_u16()),
            });
        }
        if !status.is_success() {
            let code = status.as_u16();
            let body = read_capped(resp).await.unwrap_or_default();
            let snippet: String = body.chars().take(200).collect();
            return Err(format!("HTTP {code} from {}", parsed.host_str().unwrap_or("server"))
                + if snippet.trim().is_empty() { "" } else { ": " });
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = read_capped(resp).await?;
        let fetched = Fetched {
            final_url: current,
            content_type,
            body,
        };
        if let Some(ttl) = cache_ttl(&fetched.final_url) {
            let key = format!("{accept}|{}", fetched.final_url);
            cache_store(key, fetched.clone(), ttl);
            if url.trim() != fetched.final_url {
                cache_store(format!("{accept}|{}", url.trim()), fetched.clone(), ttl);
            }
        }
        return Ok(fetched);
    }
    Err(format!("too many redirects fetching {url}"))
}

async fn read_capped(resp: reqwest::Response) -> Result<String, String> {
    let t_read = Instant::now();
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    let result = async {
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("reading response: {e}"))?;
        if buf.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(format!(
                "response is larger than the {} MB safety limit",
                MAX_BODY_BYTES / (1024 * 1024)
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).to_string())
    }
    .await;
    add_external_wait(t_read);
    result
}

fn describe_transport_error(host: &str, e: reqwest::Error) -> String {
    if e.is_timeout() {
        format!("request to {host} timed out")
    } else if e.is_connect() {
        format!("could not connect to {host} (offline, DNS failure or service down)")
    } else {
        format!("request to {host} failed: {e}")
    }
}

/// Fetch JSON and return it, with an HTTP error message built from the status.
pub async fn get_json(cfg: &ResearchConfig, url: &str) -> Result<Value, String> {
    let f = safe_get(cfg, url, "application/json").await?;
    serde_json::from_str::<Value>(&f.body)
        .map_err(|e| format!("invalid JSON from {}: {e}", host_label(&f.final_url)))
}

pub fn host_label(url: &str) -> String {
    super::extract::host_of(url).unwrap_or_else(|| "server".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(url: &str) -> ResearchConfig {
        let mut c = ResearchConfig::default();
        c.searxng_url = url.into();
        c
    }

    #[test]
    fn searxng_origin_matches_only_its_own_origin() {
        let cfg = cfg_with("https://scabbers.tail412327.ts.net:8888");
        let origin = trusted_searxng_origin(&cfg).unwrap();
        let same = reqwest::Url::parse("https://scabbers.tail412327.ts.net:8888/search?q=x&format=json").unwrap();
        let other_host = reqwest::Url::parse("https://example.com:8888/search?q=x").unwrap();
        let other_port = reqwest::Url::parse("https://scabbers.tail412327.ts.net:9999/search").unwrap();
        let other_scheme = reqwest::Url::parse("http://scabbers.tail412327.ts.net:8888/search").unwrap();
        assert!(same_origin(&same, &origin));
        assert!(!same_origin(&other_host, &origin));
        assert!(!same_origin(&other_port, &origin));
        assert!(!same_origin(&other_scheme, &origin));
    }

    #[test]
    fn no_searxng_url_means_no_trusted_origin() {
        assert!(trusted_searxng_origin(&cfg_with("")).is_none());
        assert!(trusted_searxng_origin(&cfg_with("ftp://host:8888")).is_none());
        assert!(trusted_searxng_origin(&cfg_with("http://user:pw@localhost:8888")).is_none());
        assert!(trusted_searxng_origin(&cfg_with("http://localhost:8888")).is_some());
    }

    #[test]
    fn tailnet_address_is_still_not_public() {
        use super::super::extract::is_public_ip;
        let ip: IpAddr = "100.99.222.50".parse().unwrap();
        assert!(!is_public_ip(ip));
    }

    #[test]
    fn cache_ttl_separates_live_news_and_reference_queries() {
        // Breaking / "right now" queries are never cached or served stale.
        for url in [
            "https://searx/search?q=score+right+now&format=json",
            "https://searx/search?q=score%20right%20now&format=json",
            "https://searx/search?q=breaking+news&format=json",
            "https://searx/search?q=just+now+update&format=json",
        ] {
            assert_eq!(cache_ttl(url), None, "{url}");
        }
        // News / current-events queries get a short 30 s TTL.
        for url in [
            "https://searx/search?q=world+news&format=json",
            "https://searx/search?q=weather+today&format=json",
            "https://searx/search?q=nba+score&format=json",
        ] {
            assert_eq!(cache_ttl(url), Some(Duration::from_secs(30)), "{url}");
        }
        // Stable reference queries get the 5-minute TTL.
        for url in [
            "https://searx/search?q=capital+of+australia&format=json",
            "https://en.wikipedia.org/w/api.php?action=query&titles=Curie",
        ] {
            assert_eq!(cache_ttl(url), Some(Duration::from_secs(300)), "{url}");
        }
    }

    #[test]
    fn response_cache_returns_and_expires_entries() {
        clear_response_cache();
        let key = "test|https://example.test/x".to_string();
        let fetched = Fetched {
            final_url: "https://example.test/x".into(),
            content_type: "text/plain".into(),
            body: "ok".into(),
        };
        cache_store(key.clone(), fetched.clone(), Duration::from_secs(60));
        let hit = cache_lookup(&key).expect("cache hit");
        assert_eq!(hit.body, "ok");
        clear_response_cache();
        assert!(cache_lookup(&key).is_none());
    }
}
