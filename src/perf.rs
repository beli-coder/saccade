//! Harness performance budgets and microsecond timing logs.
//!
//! Everything here covers control-plane work only (no model inference, no
//! network RTT): cached schema attach, compact state building, request JSON
//! assembly, argument sanitization, SSE frame parsing, circuit-open bypass.
//! Each step has a hard ceiling (see `BUDGETS`); `perf turn:` log lines carry
//! microsecond timings and `warn=budget_exceeded` when the total overruns.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Hard ceilings in nanoseconds. Values mirror the documented table
/// (500 ns = 0.5 µs, 5 ms = 5_000_000 ns).
pub const NS_PER_US: u64 = 1_000;
pub const NS_PER_MS: u64 = 1_000 * NS_PER_US;

pub const CIRCUIT_CHECK_NS: u64 = 5 * NS_PER_US;
pub const DNS_CACHED_NS: u64 = 5 * NS_PER_US;
pub const SCHEMA_ATTACH_NS: u64 = 50 * NS_PER_US;
pub const STATE_BUILD_NS: u64 = 150 * NS_PER_US;
pub const JSON_ASSEMBLE_NS: u64 = 500 * NS_PER_US;
pub const ARGS_SANITIZE_NS: u64 = 150 * NS_PER_US;
pub const SSE_FRAME_NS: u64 = 150 * NS_PER_US;
pub const BREAKER_BYPASS_NS: u64 = 5 * NS_PER_MS;
pub const HARD_CONNECT_NS: u64 = 15 * NS_PER_MS;
/// Total harness overhead ceiling for a primary turn (5 ms).
pub const HARNESS_PRIMARY_NS: u64 = 5 * NS_PER_MS;
/// Total harness overhead ceiling for an escalation turn, warm socket (8 ms).
pub const HARNESS_ESCALATION_NS: u64 = 8 * NS_PER_MS;

/// Named steps and their ceilings.
pub const BUDGETS: &[(&str, u64)] = &[
    ("circuit_check", CIRCUIT_CHECK_NS),
    ("dns_cached", DNS_CACHED_NS),
    ("schema_attach", SCHEMA_ATTACH_NS),
    ("state_build", STATE_BUILD_NS),
    ("json_assemble", JSON_ASSEMBLE_NS),
    ("args_sanitize", ARGS_SANITIZE_NS),
    ("sse_frame", SSE_FRAME_NS),
    ("breaker_bypass", BREAKER_BYPASS_NS),
    ("hard_connect", HARD_CONNECT_NS),
];

/// Request path for the `perf turn:` log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnPath {
    Primary,
    Escalation,
    FastFallback,
}

impl TurnPath {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Escalation => "escalation",
            Self::FastFallback => "fast_fallback",
        }
    }

    /// Total harness overhead hard ceiling for this path.
    pub fn harness_ceiling_ns(&self) -> u64 {
        match self {
            Self::Escalation => HARNESS_ESCALATION_NS,
            Self::Primary | Self::FastFallback => HARNESS_PRIMARY_NS,
        }
    }
}

/// Accumulated control-plane timings for one turn, in nanoseconds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnTiming {
    /// Pre-cached tool-schema lookup/attach.
    pub schema_ns: u64,
    /// Compact decision `state` building.
    pub state_ns: u64,
    /// Request JSON assembly (serialization).
    pub serialize_ns: u64,
    /// Tool-call argument sanitization.
    pub sanitize_ns: u64,
    /// Everything else in the harness (routing, breaker check, dispatch).
    pub other_ns: u64,
    /// True when the escalation address was already resolved (no DNS).
    pub dns_cached: bool,
    /// Model id used for this request (attribution only, no effect on timing).
    pub routed_model: String,
    /// Thinking / reasoning field actually sent (`think=false`, `effort=high`)
    /// or `None` when no such field was serialized.
    pub think: Option<String>,
}

impl TurnTiming {
    pub fn total_ns(&self) -> u64 {
        self.schema_ns
            .saturating_add(self.state_ns)
            .saturating_add(self.serialize_ns)
            .saturating_add(self.sanitize_ns)
            .saturating_add(self.other_ns)
    }

    pub fn over_budget(&self, path: TurnPath) -> bool {
        self.budget_overrun(path).is_some()
    }

    /// The first ceiling this turn exceeded, as `(what, ceiling_ns)`. The
    /// total harness budget is checked first, then each measured step. Used so
    /// the `perf turn:` warning names the ceiling that actually tripped
    /// (a step ceiling can be far below the total harness ceiling).
    pub fn budget_overrun(&self, path: TurnPath) -> Option<(&'static str, u64)> {
        if self.total_ns() > path.harness_ceiling_ns() {
            return Some(("total", path.harness_ceiling_ns()));
        }
        if self.schema_ns > SCHEMA_ATTACH_NS {
            return Some(("schema_attach", SCHEMA_ATTACH_NS));
        }
        if self.state_ns > STATE_BUILD_NS {
            return Some(("state_build", STATE_BUILD_NS));
        }
        if self.serialize_ns > JSON_ASSEMBLE_NS {
            return Some(("json_assemble", JSON_ASSEMBLE_NS));
        }
        if self.sanitize_ns > ARGS_SANITIZE_NS {
            return Some(("args_sanitize", ARGS_SANITIZE_NS));
        }
        None
    }

    /// `perf turn: path=... harness_us=... schema_us=... serialize_us=... dns_cached=... warn=...`
    pub fn log_line(&self, path: TurnPath) -> String {
        let warn = if self.over_budget(path) { "budget_exceeded" } else { "none" };
        let model = if self.routed_model.trim().is_empty() { "-" } else { self.routed_model.trim() };
        // `think` holds the serialized field text (e.g. `think=false`); print
        // it once instead of `think=think=false`.
        let think = match self.think.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) if t.contains('=') => t.to_string(),
            Some(t) => format!("think={t}"),
            None => "think=none".to_string(),
        };
        format!(
            "perf turn: path={} model={} {} harness_us={} schema_us={} serialize_us={} dns_cached={} warn={warn}",
            path.as_str(),
            model,
            think,
            self.total_ns() / NS_PER_US,
            self.schema_ns / NS_PER_US,
            self.serialize_ns / NS_PER_US,
            self.dns_cached,
        )
    }

    /// Emit the `perf turn:` line (and a warning when over budget).
    pub fn emit(&self, path: TurnPath) {
        let line = self.log_line(path);
        if let Some((what, ceiling_ns)) = self.budget_overrun(path) {
            crate::logging::warn(&format!(
                "{line} over={what} ceiling_us={} step_us={}",
                ceiling_ns / NS_PER_US,
                match what {
                    "schema_attach" => self.schema_ns / NS_PER_US,
                    "state_build" => self.state_ns / NS_PER_US,
                    "json_assemble" => self.serialize_ns / NS_PER_US,
                    "args_sanitize" => self.sanitize_ns / NS_PER_US,
                    _ => self.total_ns() / NS_PER_US,
                }
            ));
        } else {
            crate::logging::info(&line);
        }
    }
}

/// Per-turn stopwatch for the `enter->first token` / TTFT measurement. A
/// `restart()` at the start of every turn, retry and request keeps the
/// measurement from accumulating across the session.
#[derive(Clone, Debug, Default)]
pub struct TurnClock {
    started: Option<Instant>,
}

impl TurnClock {
    /// Start measuring a new turn/request from now.
    pub fn restart(&mut self) {
        self.started = Some(Instant::now());
    }

    /// Elapsed time since the last `restart`, or `None` if never started.
    pub fn elapsed(&self) -> Option<Duration> {
        self.started.map(|t| t.elapsed())
    }

    /// Elapsed milliseconds since the last `restart` (saturating at u64::MAX).
    pub fn elapsed_ms(&self) -> Option<u64> {
        self.elapsed().map(|d| d.as_millis().min(u64::MAX as u128) as u64)
    }

    /// Whether the clock is running.
    pub fn is_running(&self) -> bool {
        self.started.is_some()
    }
}

/// Millisecond timer around a step; adds the elapsed nanoseconds to `slot`.
pub fn time_ns<T>(slot: &mut u64, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let out = f();
    *slot = slot.saturating_add(t.elapsed().as_nanos().min(u64::MAX as u128) as u64);
    out
}

/// Async/tokio-free helper: current monotonic nanosecond stamp.
pub fn stamp() -> Instant {
    Instant::now()
}

/// One-shot measured step returned as nanoseconds (for tests/benches).
pub fn measure_ns(f: impl FnOnce()) -> u64 {
    let t = Instant::now();
    f();
    t.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

/// Shared max-observed counter for a named step (cheap, lock-free).
#[derive(Debug, Default)]
pub struct MaxCounter(AtomicU64);

impl MaxCounter {
    pub fn observe(&self, ns: u64) -> u64 {
        self.0.fetch_max(ns, Ordering::Relaxed)
    }
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_match_the_documented_table() {
        let get = |n: &str| BUDGETS.iter().find(|(k, _)| *k == n).unwrap().1;
        assert_eq!(get("circuit_check"), 5_000);
        assert_eq!(get("dns_cached"), 5_000);
        assert_eq!(get("schema_attach"), 50_000);
        assert_eq!(get("state_build"), 150_000);
        assert_eq!(get("json_assemble"), 500_000);
        assert_eq!(get("args_sanitize"), 150_000);
        assert_eq!(get("sse_frame"), 150_000);
        assert_eq!(get("breaker_bypass"), 5_000_000);
        assert_eq!(get("hard_connect"), 15_000_000);
        assert_eq!(HARNESS_PRIMARY_NS, 5_000_000);
        assert_eq!(HARNESS_ESCALATION_NS, 8_000_000);
    }

    #[test]
    fn timing_accumulates_and_flags_over_budget() {
        let mut t = TurnTiming { dns_cached: true, ..Default::default() };
        time_ns(&mut t.schema_ns, || std::hint::black_box(1 + 1));
        time_ns(&mut t.serialize_ns, || std::hint::black_box(2 + 2));
        assert!(t.total_ns() >= t.schema_ns + t.serialize_ns);
        assert!(!t.over_budget(TurnPath::Primary));

        let over = TurnTiming { schema_ns: 10, serialize_ns: HARNESS_PRIMARY_NS + 1, dns_cached: true, ..Default::default() };
        assert!(over.over_budget(TurnPath::Primary));
        assert_eq!(
            over.log_line(TurnPath::Primary),
            format!("perf turn: path=primary model=- think=none harness_us={} schema_us=0 serialize_us={} dns_cached=true warn=budget_exceeded", over.total_ns() / NS_PER_US, over.serialize_ns / NS_PER_US)
        );
        // The same total is still under the escalation ceiling only if it fits.
        let small = TurnTiming { schema_ns: 5_000, serialize_ns: 400_000, state_ns: 50_000, dns_cached: false, ..Default::default() };
        assert_eq!(
            small.log_line(TurnPath::Escalation),
            "perf turn: path=escalation model=- think=none harness_us=455 schema_us=5 serialize_us=400 dns_cached=false warn=none"
        );
        assert_eq!(small.log_line(TurnPath::FastFallback).split("warn=").nth(1), Some("none"));
    }

    #[test]
    fn single_step_over_ceiling_is_flagged_even_when_total_is_small() {
        let t = TurnTiming { schema_ns: SCHEMA_ATTACH_NS + 1, dns_cached: true, ..Default::default() };
        assert!(t.over_budget(TurnPath::Escalation));
        assert!(t.log_line(TurnPath::Primary).ends_with("warn=budget_exceeded"));
    }

    #[test]
    fn log_line_carries_model_and_think_without_changing_budgets() {
        let t = TurnTiming {
            routed_model: "model-x".into(),
            think: Some("think=false".into()),
            dns_cached: true,
            ..Default::default()
        };
        let line = t.log_line(TurnPath::Primary);
        assert!(line.starts_with("perf turn: path=primary model=model-x think=false "), "{line}");
        assert!(line.ends_with("warn=none"), "{line}");
        assert!(!t.over_budget(TurnPath::Primary));
        // A serialized effort field is printed once, not as `think=effort=...`.
        let e = TurnTiming { think: Some("effort=high".into()), dns_cached: true, ..Default::default() };
        assert!(e.log_line(TurnPath::Escalation).contains(" effort=high "), "{line}");
    }

    #[test]
    fn budget_overrun_names_the_ceiling_that_tripped() {
        // Small total, but the JSON-assemble step is over its own 500 us cap.
        let t = TurnTiming { serialize_ns: JSON_ASSEMBLE_NS + 1, dns_cached: true, ..Default::default() };
        assert!(t.total_ns() < HARNESS_PRIMARY_NS);
        assert!(t.over_budget(TurnPath::Primary));
        let (what, ceiling) = t.budget_overrun(TurnPath::Primary).unwrap();
        assert_eq!((what, ceiling), ("json_assemble", JSON_ASSEMBLE_NS));
        let over = TurnTiming { serialize_ns: HARNESS_PRIMARY_NS + 1, ..Default::default() };
        assert_eq!(over.budget_overrun(TurnPath::Primary), Some(("total", HARNESS_PRIMARY_NS)));
        // Escalation gets the larger total ceiling.
        let e = TurnTiming { other_ns: 5_500_000, ..Default::default() };
        assert!(e.over_budget(TurnPath::Primary));
        assert!(!e.over_budget(TurnPath::Escalation));
    }

    #[test]
    fn turn_clock_measures_each_turn_independently() {
        let mut c = TurnClock::default();
        assert!(!c.is_running());
        c.restart();
        std::thread::sleep(Duration::from_millis(12));
        let first = c.elapsed_ms().unwrap();
        assert!(first >= 10, "{first}");
        // A second turn restarts the stopwatch instead of accumulating.
        c.restart();
        std::thread::sleep(Duration::from_millis(2));
        let second = c.elapsed_ms().unwrap();
        assert!(second < first, "second {second} should be less than first {first}");
        assert!(second < 200, "{second}");
    }

    #[test]
    fn max_counter_is_lock_free_and_keeps_the_peak() {
        let c = MaxCounter::default();
        // fetch_max returns the previous value; get() keeps the peak.
        c.observe(10);
        assert_eq!(c.get(), 10);
        c.observe(3);
        assert_eq!(c.get(), 10);
        c.observe(99);
        assert_eq!(c.get(), 99);
    }
}
