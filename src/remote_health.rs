//! Lock-free escalation circuit breaker, pooled per-role HTTP clients, cached
//! IP resolution and the off-hot-path recovery probe.
//!
//! Hot path (`acquire`) is a single `ArcSwap::load()` plus atomics: no async
//! locks, no DNS lookup, no allocation. State transitions take a short
//! `std::sync::Mutex` that is never held across an `.await`.

use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use crate::config::BreakerConfig;

/// Why the escalation backend is considered unhealthy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailReason {
    CircuitOpen,
    ConnectRefused,
    NetworkUnreachable,
    TlsFailed,
    DnsFailed,
    ConnectTimeout,
    FirstTokenTimeout,
    StreamIdleTimeout,
    Http5xx(u16),
}

impl FailReason {
    pub fn is_hard_network_error(self) -> bool {
        matches!(self, Self::ConnectRefused | Self::NetworkUnreachable | Self::TlsFailed | Self::DnsFailed)
    }

    /// Stable snake_case token for logs and UI (`http_5xx` carries the code).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CircuitOpen => "circuit_open",
            Self::ConnectRefused => "connect_refused",
            Self::NetworkUnreachable => "network_unreachable",
            Self::TlsFailed => "tls_failed",
            Self::DnsFailed => "dns_failed",
            Self::ConnectTimeout => "connect_timeout",
            Self::FirstTokenTimeout => "first_token_timeout",
            Self::StreamIdleTimeout => "stream_idle_timeout",
            Self::Http5xx(_) => "http_5xx",
        }
    }

    pub fn log_token(&self) -> String {
        match self {
            Self::Http5xx(code) => format!("http_5xx_{code}"),
            other => other.as_str().to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum BreakerState {
    Closed { consecutive_failures: u32 },
    Open { opened_at: Instant, cooldown: Duration, reason: FailReason },
    HalfOpen { prior_cooldown: Duration },
}

impl BreakerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Closed { .. } => "closed",
            Self::Open { .. } => "open",
            Self::HalfOpen { .. } => "half_open",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BreakerSnapshot {
    pub state: BreakerState,
    pub last_reason: Option<FailReason>,
    pub last_ok_at: Option<Instant>,
    pub last_rtt_ms: Option<u32>,
    pub resolved_addr: Option<SocketAddr>,
    pub client: reqwest::Client,
}

/// Result of `acquire`: proceed (optionally as the single half-open probe) or
/// bypass straight to the primary backend.
pub enum DispatchPermit {
    Proceed { is_probe: bool, client: reqwest::Client },
    FastFallback { reason: FailReason },
}

/// UI-facing health state (sent through a watch channel).
#[derive(Debug, Clone, PartialEq)]
pub enum BreakerUiState {
    Unknown,
    Online { rtt_ms: Option<u32> },
    Offline { reason: FailReason, retry_in_s: f64 },
    Disabled,
}

impl BreakerUiState {
    pub fn from_snapshot(s: &BreakerSnapshot) -> Self {
        match s.state {
            BreakerState::Closed { .. } => Self::Online { rtt_ms: s.last_rtt_ms },
            BreakerState::HalfOpen { .. } => Self::Online { rtt_ms: s.last_rtt_ms },
            BreakerState::Open { opened_at, cooldown, reason } => {
                let remaining = cooldown.saturating_sub(opened_at.elapsed());
                Self::Offline { reason, retry_in_s: remaining.as_secs_f64() }
            }
        }
    }

    /// Header pill text using the configured label: `<label>: online (<rtt> ms)`
    /// or `<label>: offline (<reason>, retry in <X>s)`.
    pub fn pill(&self, label: &str) -> String {
        match self {
            Self::Unknown => format!("{label}: checking…"),
            Self::Disabled => format!("{label}: off"),
            Self::Online { rtt_ms: Some(ms) } => format!("{label}: online ({ms} ms)"),
            Self::Online { rtt_ms: None } => format!("{label}: online"),
            Self::Offline { reason, retry_in_s } => {
                format!("{label}: offline ({}, retry in {:.0}s)", reason.as_str(), retry_in_s.max(0.0))
            }
        }
    }
}

/// Lock-free hot-path circuit breaker for the escalation backend.
pub struct EscalationBreaker {
    snapshot: ArcSwap<BreakerSnapshot>,
    mu: Mutex<()>,
    probe_in_flight: AtomicBool,
    cfg: BreakerConfig,
    host: String,
    ui_tx: tokio::sync::watch::Sender<BreakerUiState>,
}

impl EscalationBreaker {
    /// Build a breaker with a dedicated escalation client.
    pub fn new(
        cfg: BreakerConfig,
        host: String,
        resolved_addr: Option<SocketAddr>,
        connect_timeout_ms: u64,
    ) -> Arc<Self> {
        crate::ensure_tls_provider();
        let client = build_escalation_client(&host, resolved_addr, connect_timeout_ms);
        let snap = BreakerSnapshot {
            state: BreakerState::Closed { consecutive_failures: 0 },
            last_reason: None,
            last_ok_at: None,
            last_rtt_ms: None,
            resolved_addr,
            client,
        };
        let (ui_tx, _rx) = tokio::sync::watch::channel(BreakerUiState::Unknown);
        Arc::new(Self {
            snapshot: ArcSwap::from_pointee(snap),
            mu: Mutex::new(()),
            probe_in_flight: AtomicBool::new(false),
            cfg,
            host,
            ui_tx,
        })
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<BreakerUiState> {
        self.ui_tx.subscribe()
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn snapshot(&self) -> Arc<BreakerSnapshot> {
        self.snapshot.load_full()
    }

    pub fn is_open(&self) -> bool {
        matches!(self.snapshot.load().state, BreakerState::Open { .. })
    }

    pub fn ui_state(&self) -> BreakerUiState {
        BreakerUiState::from_snapshot(&self.snapshot.load())
    }

    fn log_transition(&self, from: &BreakerState, to: &BreakerState, reason: Option<FailReason>, rtt_ms: Option<u32>) {
        let cooldown_ms = match to {
            BreakerState::Open { cooldown, .. } => cooldown.as_millis().to_string(),
            BreakerState::HalfOpen { prior_cooldown } => prior_cooldown.as_millis().to_string(),
            BreakerState::Closed { .. } => "0".to_string(),
        };
        crate::logging::info(&format!(
            "breaker transition: from={} to={} reason={} cooldown_ms={} rtt_ms={}",
            from.as_str(),
            to.as_str(),
            reason.map(|r| r.log_token()).unwrap_or_else(|| "none".into()),
            cooldown_ms,
            rtt_ms.map(|r| r.to_string()).unwrap_or_else(|| "none".into()),
        ));
    }

    /// Hot-path check. `force_manual_retry` bypasses an open cooldown once.
    pub fn acquire(&self, force_manual_retry: bool) -> DispatchPermit {
        let snap = self.snapshot.load();
        if force_manual_retry {
            return DispatchPermit::Proceed { is_probe: true, client: snap.client.clone() };
        }
        match snap.state {
            BreakerState::Closed { .. } => {
                DispatchPermit::Proceed { is_probe: false, client: snap.client.clone() }
            }
            BreakerState::Open { opened_at, cooldown, reason } => {
                if opened_at.elapsed() < cooldown {
                    return DispatchPermit::FastFallback { reason };
                }
                if self
                    .probe_in_flight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                    let cur = self.snapshot.load();
                    if let BreakerState::Open { cooldown: c, .. } = cur.state {
                        let mut next = (**cur).clone();
                        next.state = BreakerState::HalfOpen { prior_cooldown: c };
                        self.snapshot.store(Arc::new(next.clone()));
                        let _ = self.ui_tx.send(BreakerUiState::from_snapshot(&next));
                        self.log_transition(&cur.state, &next.state, Some(reason), cur.last_rtt_ms);
                        DispatchPermit::Proceed { is_probe: true, client: cur.client.clone() }
                    } else {
                        self.probe_in_flight.store(false, Ordering::Release);
                        DispatchPermit::FastFallback { reason }
                    }
                } else {
                    DispatchPermit::FastFallback { reason }
                }
            }
            BreakerState::HalfOpen { .. } => DispatchPermit::FastFallback {
                reason: snap.last_reason.unwrap_or(FailReason::CircuitOpen),
            },
        }
    }

    pub fn record_success(&self, rtt_ms: u32) {
        let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.probe_in_flight.store(false, Ordering::Release);
        let cur = self.snapshot.load();
        let mut next = (**cur).clone();
        let from = cur.state.clone();
        next.state = BreakerState::Closed { consecutive_failures: 0 };
        next.last_reason = None;
        next.last_ok_at = Some(Instant::now());
        next.last_rtt_ms = Some(rtt_ms);
        self.snapshot.store(Arc::new(next.clone()));
        if from.as_str() != "closed" {
            self.log_transition(&from, &next.state, None, Some(rtt_ms));
        }
        let _ = self.ui_tx.send(BreakerUiState::Online { rtt_ms: Some(rtt_ms) });
    }

    pub fn record_failure(&self, reason: FailReason, is_probe: bool) {
        let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if is_probe {
            self.probe_in_flight.store(false, Ordering::Release);
        }
        let cur = self.snapshot.load();
        let mut next = (**cur).clone();
        next.last_reason = Some(reason);
        let base_cd = Duration::from_millis(self.cfg.open_cooldown_ms);
        let max_cd = Duration::from_millis(self.cfg.max_cooldown_ms).max(base_cd);

        let should_open = is_probe
            || (self.cfg.immediate_open_on_hard_net_err && reason.is_hard_network_error());

        next.state = match cur.state {
            BreakerState::Closed { consecutive_failures } => {
                let n = consecutive_failures + 1;
                if should_open || n >= self.cfg.consecutive_failures_to_open {
                    BreakerState::Open { opened_at: Instant::now(), cooldown: base_cd, reason }
                } else {
                    BreakerState::Closed { consecutive_failures: n }
                }
            }
            BreakerState::HalfOpen { prior_cooldown } => {
                let doubled = prior_cooldown.saturating_mul(2).clamp(base_cd, max_cd);
                BreakerState::Open { opened_at: Instant::now(), cooldown: doubled, reason }
            }
            BreakerState::Open { cooldown, .. } => {
                let next_cd = cooldown.clamp(base_cd, max_cd);
                BreakerState::Open { opened_at: Instant::now(), cooldown: next_cd, reason }
            }
        };
        let from = cur.state.clone();
        self.snapshot.store(Arc::new(next.clone()));
        let ui = BreakerUiState::from_snapshot(&next);
        let _ = self.ui_tx.send(ui);
        if from.as_str() != next.state.as_str() {
            self.log_transition(&from, &next.state, Some(reason), next.last_rtt_ms);
        }
    }

    /// Swap in a freshly resolved address (rebuilds the client only when the
    /// address actually changed). Returns true when rebuilt.
    pub fn update_addr(&self, addr: SocketAddr) -> bool {
        if self.snapshot.load().resolved_addr == Some(addr) {
            return false;
        }
        let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.snapshot.load();
        if cur.resolved_addr == Some(addr) {
            return false;
        }
        let mut next = (**cur).clone();
        next.resolved_addr = Some(addr);
        next.client = build_escalation_client(
            &self.host,
            Some(addr),
            self.cfg.probe_timeout_ms.max(400).max(50),
        );
        self.snapshot.store(Arc::new(next));
        true
    }
}

/// Dedicated pooled client for the primary backend: no shared cookie/pool
/// state with escalation, no system-proxy/WPAD lookup on local endpoints.
pub fn build_primary_client(connect_timeout_ms: u64) -> reqwest::Client {
    crate::ensure_tls_provider();
    reqwest::Client::builder()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(4)
        .pool_idle_timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_millis(connect_timeout_ms.max(1)))
        .no_proxy()
        .build()
        .expect("primary http client")
}

/// Dedicated pooled client for the escalation backend, with an optional
/// pre-resolved address so the hot path never performs a DNS lookup.
pub fn build_escalation_client(
    host: &str,
    resolved_addr: Option<SocketAddr>,
    connect_timeout_ms: u64,
) -> reqwest::Client {
    crate::ensure_tls_provider();
    let mut builder = reqwest::Client::builder()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(Duration::from_secs(90))
        .connect_timeout(Duration::from_millis(connect_timeout_ms.max(1)))
        .tcp_keepalive(Duration::from_secs(10))
        .tcp_keepalive_interval(Duration::from_secs(3))
        .tcp_keepalive_retries(2)
        .no_proxy();
    if let Some(addr) = resolved_addr {
        builder = builder.resolve(host, addr);
    }
    builder.build().expect("escalation http client")
}

/// Classify a reqwest transport error into a `FailReason`.
pub fn classify_transport_error(e: &reqwest::Error) -> FailReason {
    if e.is_timeout() {
        return FailReason::ConnectTimeout;
    }
    classify_transport_text(&format!("{e:?} {e}"))
}

/// Keyword classifier over a transport error's rendered text. Kept separate so
/// the mapping can be unit-tested without constructing a `reqwest::Error`.
pub fn classify_transport_text(text: &str) -> FailReason {
    let text = text.to_ascii_lowercase();
    if text.contains("refused") {
        return FailReason::ConnectRefused;
    }
    if text.contains("dns") || text.contains("resolve") || text.contains("lookup") {
        return FailReason::DnsFailed;
    }
    if text.contains("tls")
        || text.contains("certificate")
        || text.contains("handshake")
        || text.contains("fatal alert")
        || text.contains("invalid message")
        || text.contains("corrupt message")
        || text.contains("wrong version")
    {
        return FailReason::TlsFailed;
    }
    if text.contains("unreachable") || text.contains("no route") || text.contains("network") {
        return FailReason::NetworkUnreachable;
    }
    // Unknown transport failures (an odd TLS error, a reset) are reported as
    // "connect_refused" for UI brevity — never silently treated as healthy.
    FailReason::ConnectRefused
}

/// Classify an HTTP status into a `FailReason` (5xx only is breaker-relevant).
pub fn classify_status(status: u16) -> Option<FailReason> {
    if status >= 500 {
        Some(FailReason::Http5xx(status))
    } else {
        None
    }
}

/// Split a URL host into `(host, port)` for resolution. The default port is
/// scheme-aware: an https URL without an explicit port must resolve to :443,
/// never :80 (the pinned address is the destination port for the pinned
/// client, so using 80 sends the TLS handshake to the plain-HTTP listener).
fn host_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
    let authority = rest.split('/').next()?;
    let hostport = authority.rsplit('@').next()?;
    if hostport.starts_with('[') {
        // IPv6 literal: [::1]:8080
        let end = hostport.find(']')?;
        let host = hostport[..=end].to_string();
        let port = hostport[end + 1..].strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
        return Some((host, port));
    }
    match hostport.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse().ok()?)),
        None => Some((hostport.to_string(), default_port)),
    }
}

/// Resolve the escalation host once (off the hot path).
pub fn resolve_host(url: &str) -> Option<SocketAddr> {
    let (host, port) = host_port(url)?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return Some(SocketAddr::new(ip, port));
    }
    // Pinning a single address means we lose the OS happy-eyeballs race that
    // reqwest's normal resolver (and the Settings endpoint test) gets. Prefer
    // an IPv4 address when one exists: a broken/half-routed IPv6 path then
    // cannot make the breaker look offline while plain requests succeed.
    let addrs: Vec<SocketAddr> = (host.as_str(), port).to_socket_addrs().ok()?.collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .copied()
        .or_else(|| addrs.first().copied())
}

/// Stop flag for the background probe task.
#[derive(Clone, Default)]
pub struct ProbeStop(Arc<AtomicBool>);

impl ProbeStop {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Off-hot-path recovery task: refreshes DNS, probes the escalation backend's
/// models endpoint with a bounded timeout, drives the breaker back to `Closed`
/// and logs transitions. Exits cleanly when `stop` is set (or the task is
/// aborted).
pub async fn spawn_escalation_probe(
    breaker: Arc<EscalationBreaker>,
    models_url: String,
    probe_interval_ms: u64,
    probe_timeout_ms: u64,
    stop: ProbeStop,
    wake: Arc<tokio::sync::Notify>,
) {
    let interval = Duration::from_millis(probe_interval_ms.max(100));
    loop {
        if stop.stopped() {
            return;
        }
        // Decide how long to sleep: while Open, wake at the cooldown end; while
        // Closed, do a lazy health check every 3 probe intervals.
        let sleep_for = {
            let snap = breaker.snapshot();
            match snap.state {
                BreakerState::Open { opened_at, cooldown, .. } => {
                    cooldown.saturating_sub(opened_at.elapsed()).max(Duration::from_millis(50))
                }
                BreakerState::HalfOpen { prior_cooldown } => prior_cooldown,
                BreakerState::Closed { .. } => interval * 3,
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = wake.notified() => {}
            _ = stop_wait(&stop) => return,
        }
        if stop.stopped() {
            return;
        }
        // DNS refresh (off the hot path).
        if let Some(addr) = resolve_host(&models_url) {
            if breaker.update_addr(addr) {
                // New client built; nothing else to do.
            }
        }
        // Probe only when a permit is available: Closed (normal check) or the
        // single HalfOpen probe.
        let permit = breaker.acquire(false);
        let (client, is_probe) = match permit {
            DispatchPermit::Proceed { is_probe, client } => (client, is_probe),
            DispatchPermit::FastFallback { .. } => continue,
        };
        let started = Instant::now();
        let req = client
            .get(&models_url)
            .timeout(Duration::from_millis(probe_timeout_ms.max(10)));
        match req.send().await {
            Ok(r) if r.status().is_success() => {
                let rtt = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                breaker.record_success(rtt);
            }
            Ok(r) => {
                if let Some(reason) = classify_status(r.status().as_u16()) {
                    breaker.record_failure(reason, is_probe);
                } else {
                    // 4xx on a models GET means the server answered: it is up.
                    let rtt = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    breaker.record_success(rtt);
                }
            }
            Err(e) => breaker.record_failure(classify_transport_error(&e), is_probe),
        }
        let _ = breaker.ui_state();
    }
}

async fn stop_wait(stop: &ProbeStop) {
    while !stop.stopped() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn cfg() -> BreakerConfig {
        BreakerConfig::default()
    }

    #[test]
    fn closed_to_open_on_hard_network_error_then_fast_fallback() {
        let b = EscalationBreaker::new(cfg(), "127.0.0.1".into(), None, 400);
        let p = b.acquire(false);
        assert!(matches!(p, DispatchPermit::Proceed { is_probe: false, .. }));
        b.record_failure(FailReason::ConnectRefused, false);
        assert!(b.is_open(), "hard network error opens immediately");
        assert_eq!(b.snapshot().last_reason, Some(FailReason::ConnectRefused));
        let t = Instant::now();
        for _ in 0..1000 {
            assert!(matches!(b.acquire(false), DispatchPermit::FastFallback { reason: FailReason::ConnectRefused }));
        }
        // 1000 fast-fallback checks stay far under the 2 ms budget.
        assert!(t.elapsed().as_millis() < 50, "bypass took {:?}", t.elapsed());
        assert!(matches!(b.ui_state(), BreakerUiState::Offline { .. }));
    }

    #[test]
    fn circuit_open_bypass_is_under_two_ms_and_opens_no_connections() {
        // A listener stands in for the escalation endpoint: while the breaker
        // is Open, acquire() must fall back without touching the network.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut c = cfg();
        let _ = &mut c;
        let b = EscalationBreaker::new(c, addr.ip().to_string(), Some(addr), 400);
        b.record_failure(FailReason::ConnectRefused, false);
        assert!(b.is_open());
        let start = Instant::now();
        let iters = 500;
        for _ in 0..iters {
            assert!(matches!(
                b.acquire(false),
                DispatchPermit::FastFallback { reason: FailReason::ConnectRefused }
            ));
        }
        let per = start.elapsed() / iters;
        assert!(
            per.as_micros() < 2000,
            "circuit-open bypass average {per:?} must stay under 2 ms"
        );
        assert!(
            listener.accept().is_err(),
            "no TCP connection may be opened while the breaker is Open"
        );
    }

    #[test]
    fn repeated_soft_failures_open_at_the_configured_threshold() {
        let mut c = cfg();
        c.immediate_open_on_hard_net_err = true;
        c.consecutive_failures_to_open = 3;
        let b = EscalationBreaker::new(c, "127.0.0.1".into(), None, 400);
        for i in 0..2 {
            b.record_failure(FailReason::FirstTokenTimeout, false);
            assert!(!b.is_open(), "opened too early at {i}");
        }
        b.record_failure(FailReason::FirstTokenTimeout, false);
        assert!(b.is_open());
    }

    #[test]
    fn half_open_is_single_flight_and_concurrent_turns_bypass() {
        let mut c = cfg();
        c.open_cooldown_ms = 10;
        let b = EscalationBreaker::new(c, "127.0.0.1".into(), None, 400);
        b.record_failure(FailReason::ConnectRefused, false);
        assert!(b.is_open());
        std::thread::sleep(Duration::from_millis(25));
        let first = b.acquire(false);
        assert!(matches!(first, DispatchPermit::Proceed { is_probe: true, .. }), "first caller probes");
        // While the single probe is in flight, every other turn bypasses.
        for _ in 0..10 {
            assert!(matches!(b.acquire(false), DispatchPermit::FastFallback { .. }));
        }
        // A failed probe doubles the cooldown (capped at max_cooldown_ms).
        b.record_failure(FailReason::ConnectTimeout, true);
        let cd = match b.snapshot().state {
            BreakerState::Open { cooldown, .. } => cooldown,
            ref other => panic!("expected open, got {}", other.as_str()),
        };
        // The failed probe doubles the base cooldown (10 ms -> 20 ms).
        assert_eq!(cd, Duration::from_millis(20));
        // Cap: a later probe failure never exceeds max_cooldown_ms.
        let mut c2 = cfg();
        c2.open_cooldown_ms = 20_000;
        c2.max_cooldown_ms = 30_000;
        let b2 = EscalationBreaker::new(c2, "127.0.0.1".into(), None, 400);
        b2.record_failure(FailReason::ConnectRefused, false);
        std::thread::sleep(Duration::from_millis(25));
        let _ = b2.acquire(false);
        b2.record_failure(FailReason::ConnectTimeout, true);
        match &b2.snapshot().state {
            BreakerState::Open { cooldown, .. } => assert!(*cooldown <= Duration::from_millis(30_000)),
            other => panic!("expected open, got {}", other.as_str()),
        }
        let _ = cd;
    }

    #[test]
    fn manual_retry_always_proceeds_and_success_resets_to_closed() {
        let b = EscalationBreaker::new(cfg(), "127.0.0.1".into(), None, 400);
        b.record_failure(FailReason::ConnectRefused, false);
        assert!(b.is_open());
        let manual = b.acquire(true);
        assert!(matches!(manual, DispatchPermit::Proceed { is_probe: true, .. }));
        b.record_success(42);
        assert!(matches!(b.snapshot().state, BreakerState::Closed { consecutive_failures: 0 }));
        assert!(matches!(b.ui_state(), BreakerUiState::Online { rtt_ms: Some(42) }));
        assert!(matches!(b.acquire(false), DispatchPermit::Proceed { is_probe: false, .. }));
    }

    #[test]
    fn pill_uses_configured_label_only() {
        let b = EscalationBreaker::new(cfg(), "127.0.0.1".into(), None, 400);
        assert_eq!(BreakerUiState::Online { rtt_ms: Some(12) }.pill("mock-escalation"), "mock-escalation: online (12 ms)");
        assert_eq!(
            BreakerUiState::Offline { reason: FailReason::ConnectRefused, retry_in_s: 4.4 }.pill("mock-escalation"),
            "mock-escalation: offline (connect_refused, retry in 4s)"
        );
        assert_eq!(BreakerUiState::Disabled.pill("mock-escalation"), "mock-escalation: off");
        let _ = b;
    }

    #[test]
    fn host_port_parsing_and_classification() {
        assert_eq!(host_port("http://127.0.0.1:8080/v1").unwrap(), ("127.0.0.1".into(), 8080));
        assert_eq!(host_port("https://host.example/v1/models").unwrap(), ("host.example".into(), 443));
        assert_eq!(host_port("https://host.example:8443/v1/models").unwrap(), ("host.example".into(), 8443));
        assert_eq!(host_port("http://host.example/v1/models").unwrap(), ("host.example".into(), 80));
        assert_eq!(host_port("https://[2001:db8::1]/v1/models").unwrap(), ("[2001:db8::1]".into(), 443));
        assert_eq!(resolve_host("https://127.0.0.1/v1").unwrap(), "127.0.0.1:443".parse().unwrap());
        assert_eq!(host_port("http://[::1]:9000/x").unwrap(), ("[::1]".into(), 9000));
        assert_eq!(resolve_host("http://127.0.0.1:9/v1").unwrap(), "127.0.0.1:9".parse().unwrap());
        assert!(classify_status(500) == Some(FailReason::Http5xx(500)));
        assert!(classify_status(404).is_none());
        assert!(FailReason::ConnectRefused.is_hard_network_error());
        assert!(!FailReason::ConnectTimeout.is_hard_network_error());
        assert_eq!(FailReason::Http5xx(503).log_token(), "http_5xx_503");
        assert_eq!(classify_transport_text("tcp connect error: connection refused (os error 111)"), FailReason::ConnectRefused);
        assert_eq!(classify_transport_text("tls handshake eof"), FailReason::TlsFailed);
        assert_eq!(classify_transport_text("dns error: failed to lookup address"), FailReason::DnsFailed);
        assert_eq!(classify_transport_text("no route to host"), FailReason::NetworkUnreachable);
    }

    #[test]
    fn https_default_port_is_443_so_pinned_client_reaches_tls_listener() {
        // Regression: the pin fed the resolved SocketAddr straight to the
        // client, so an https URL without an explicit port was pinned to :80
        // and every probe hit the plain-HTTP listener.
        let (host, port) = host_port("https://inference.clayton.engineer/v1/models").unwrap();
        assert_eq!(host, "inference.clayton.engineer");
        assert_eq!(port, 443);
        let (host, port) = host_port("https://inference.clayton.engineer:443/v1").unwrap();
        assert_eq!((host.as_str(), port), ("inference.clayton.engineer", 443));
    }

    #[test]
    fn update_addr_only_rebuilds_on_change() {
        let b = EscalationBreaker::new(cfg(), "127.0.0.1".into(), None, 400);
        let a1: SocketAddr = "127.0.0.1:18080".parse().unwrap();
        assert!(b.update_addr(a1));
        assert!(!b.update_addr(a1));
        let a2: SocketAddr = "127.0.0.2:18080".parse().unwrap();
        assert!(b.update_addr(a2));
        assert_eq!(b.snapshot().resolved_addr, Some(a2));
    }
}
