//! Configurable pre-routing decision gate.
//!
//! The gate speaks one structured question protocol (System One style) and is
//! fully decoupled behind `DecisionResult` / `GateReport`. Every endpoint,
//! model id, prompt, criterion, threshold and timeout comes from
//! `routing.decision` and `backends.escalation`; no model or vendor name is
//! hardcoded. Absent, disabled, unreachable or slow gates degrade cleanly to
//! the primary backend with tool tier `full`.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::chat::{ChatMessage, ImageAttachment, Role};
use crate::config::{
    DecisionConfig, EscalationConfig, decision_label, decision_models_url, decision_url,
};

pub const QUESTION_NEEDS_ESCALATION: &str = "needs_escalation";
pub const QUESTION_TOOL_TIER: &str = "tool_tier";
pub const QUESTION_INITIAL_EFFORT: &str = "initial_effort";

/// Image MIME types the decision gate forwards (other formats are skipped).
const GATE_IMAGE_MIMES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolTier {
    None,
    Basic,
    Full,
}

impl Default for ToolTier {
    fn default() -> Self {
        Self::Full
    }
}

impl ToolTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Basic => "basic",
            Self::Full => "full",
        }
    }
}

/// Protocol-neutral gate result consumed by routing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DecisionResult {
    pub needs_escalation: Option<f32>,
    pub tool_tier: Option<ToolTier>,
    pub tool_tier_full_prob: Option<f32>,
    pub initial_effort: Option<String>,
}

/// What the caller should do with this turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateAction {
    Escalate,
    Primary,
    BreakerSkip,
    DegradeFull,
}

impl GateAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Escalate => "escalate",
            Self::Primary => "primary",
            Self::BreakerSkip => "breaker_skip",
            Self::DegradeFull => "degrade_full",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeStatus {
    Ready,
    Missing,
    Error,
}

impl ProbeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Missing => "missing",
            Self::Error => "error",
        }
    }
}

/// Result of probing the configured models list.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeReport {
    pub status: ProbeStatus,
    /// Effective model id (configured id, or the first listed id when
    /// auto-pick is enabled). Empty when nothing usable is loaded.
    pub model: String,
    pub error: Option<String>,
}

impl ProbeReport {
    fn error(error: impl Into<String>) -> Self {
        Self { status: ProbeStatus::Error, model: String::new(), error: Some(error.into()) }
    }
}

/// Cached probe state owned by the app and passed to each gate run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProbeCache {
    pub last: Option<ProbeReport>,
    pub checked_at: Option<Instant>,
}

impl ProbeCache {
    pub fn is_fresh(&self, now: Instant, interval_s: u64) -> bool {
        let interval = Duration::from_secs(interval_s.max(1));
        match self.checked_at {
            Some(at) => now.saturating_duration_since(at) < interval,
            None => false,
        }
    }

    pub fn record(&mut self, report: ProbeReport, now: Instant) {
        self.last = Some(report);
        self.checked_at = Some(now);
    }

    /// Forget the cached result so the next gate run probes again.
    pub fn invalidate(&mut self) {
        self.checked_at = None;
    }

    pub fn invalidate_report(&mut self) {
        self.last = None;
        self.checked_at = None;
    }
}

/// One decision request body plus what went into it.
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionRequest {
    pub payload: Value,
    pub images: usize,
    pub state_chars: usize,
}

/// Sanitize an answer token for a `key=value` log line.
pub fn sanitize_token(s: &str) -> String {
    let out: String = s
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' })
        .collect();
    out.trim_matches('_').to_string()
}

/// Truncate `text` to at most `max` chars on a UTF-8 char boundary, appending
/// nothing (the caller knows the cap). Returns the number of chars kept.
pub fn truncate_chars(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

/// Build the compact `state` into a reusable buffer: the raw current user turn
/// plus brief recent user/assistant context, capped at `cfg.max_state_chars`.
/// Tool messages and the system prompt are excluded. No tokenizer pass.
pub fn build_state_into(cfg: &DecisionConfig, messages: &[ChatMessage], out: &mut String) -> usize {
    out.clear();
    let budget = cfg.max_state_chars.max(200) as usize;
    let Some(last_user) = messages.iter().rposition(|m| m.role == Role::User) else {
        return 0;
    };
    // Collect (role, text) for the current turn backwards; build a bounded
    // reversed list, then reverse cheaply into `out`.
    let mut pieces: Vec<(bool, &str)> = Vec::new();
    let mut used = 0usize;
    for m in messages[..=last_user].iter().rev() {
        if !matches!(m.role, Role::User | Role::Assistant) {
            continue;
        }
        let text = m.content.trim();
        if text.is_empty() {
            continue;
        }
        let prefix = if m.role == Role::User { 7 } else { 12 }; // "User: " / "Assistant: "
        let sep = if pieces.is_empty() { 0 } else { 1 };
        let remaining = budget.saturating_sub(used + prefix + sep);
        if remaining == 0 {
            break;
        }
        let body = truncate_chars(text, remaining);
        used += prefix + body.len() + sep;
        pieces.push((m.role == Role::User, body));
        if body.len() < text.len() {
            break; // budget exhausted mid-message
        }
    }
    for (i, (is_user, body)) in pieces.iter().rev().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(if *is_user { "User: " } else { "Assistant: " });
        out.push_str(body);
    }
    out.chars().count()
}

/// Convenience wrapper around `build_state_into`.
pub fn build_state(cfg: &DecisionConfig, messages: &[ChatMessage]) -> String {
    let mut out = String::with_capacity(cfg.max_state_chars.min(4096) as usize + 32);
    build_state_into(cfg, messages, &mut out);
    out
}

/// Image payloads eligible for the gate: PNG/JPEG/WebP with base64 data. Other
/// image types are skipped cleanly. `images` are already-cached data URLs; the
/// caller builds them once per attachment.
/// Gate image attachments that pass the gate's MIME and emptiness filter.
/// Exposed so callers (e.g. the bench audit) can report the exact images the
/// gate would receive without duplicating the filter.
pub fn gate_images<'a>(cfg: &DecisionConfig, images: &'a [ImageAttachment]) -> Vec<&'a ImageAttachment> {
    if !cfg.include_images {
        return Vec::new();
    }
    images
        .iter()
        .filter(|im| {
        let mime = im.mime.trim().to_ascii_lowercase();
            GATE_IMAGE_MIMES.contains(&mime.as_str()) && !im.data_b64.trim().is_empty()
        })
        .collect()
}

pub fn gate_media(cfg: &DecisionConfig, images: &[ImageAttachment]) -> Vec<Value> {
    gate_images(cfg, images)
        .into_iter()
        .map(|im| json!({"type": "image", "data": im.data_url()}))
        .collect()
}

/// Build the questions object dynamically from config.
pub fn build_questions(cfg: &DecisionConfig, esc: &EscalationConfig) -> serde_json::Map<String, Value> {
    let q = &cfg.questions;
    let mut questions = serde_json::Map::new();

    questions.insert(
        QUESTION_NEEDS_ESCALATION.into(),
        json!({"type": "noul", "instructions": q.needs_escalation}),
    );

    let mut tier_criteria = serde_json::Map::new();
    for (k, v) in &q.tool_tier.criteria {
        if !k.trim().is_empty() {
            tier_criteria.insert(k.clone(), Value::String(v.clone()));
        }
    }
    questions.insert(
        QUESTION_TOOL_TIER.into(),
        json!({
            "type": "choice",
            "instructions": q.tool_tier.instructions,
            "criteria": tier_criteria,
        }),
    );

    let levels: Vec<&str> = esc
        .reasoning_effort_levels
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let effort_param_on = esc
        .reasoning_effort_param
        .as_deref()
        .map(str::trim)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if q.initial_effort.enabled && effort_param_on && !levels.is_empty() {
        let mut criteria = serde_json::Map::new();
        for lvl in &levels {
            let text = q
                .initial_effort
                .criteria
                .get(*lvl)
                .cloned()
                .unwrap_or_else(|| (*lvl).to_string());
            criteria.insert((*lvl).to_string(), Value::String(text));
        }
        questions.insert(
            QUESTION_INITIAL_EFFORT.into(),
            json!({
                "type": "choice",
                "instructions": q.initial_effort.instructions,
                "criteria": criteria,
            }),
        );
    }
    questions
}

/// Build the single-pass decision request for this turn.
pub fn build_request(
    cfg: &DecisionConfig,
    esc: &EscalationConfig,
    messages: &[ChatMessage],
) -> DecisionRequest {
    let state = build_state(cfg, messages);
    let current_images: &[ImageAttachment] = messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map(|m| m.images.as_slice())
        .unwrap_or(&[]);
    let media = gate_media(cfg, current_images);
    let mut payload = json!({
        "state": state,
        "questions": Value::Object(build_questions(cfg, esc)),
    });
    if !cfg.model.trim().is_empty() {
        payload["model"] = json!(cfg.model.trim());
    }
    if !media.is_empty() {
        payload["media"] = Value::Array(media.clone());
    }
    DecisionRequest {
        payload,
        images: media.len(),
        state_chars: state.chars().count(),
    }
}

/// Per-question raw answer values (each may be absent or carry an `error`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RawAnswers {
    pub needs_escalation: Option<f32>,
    pub tool_tier: Option<String>,
    pub full_prob: Option<f32>,
    pub initial_effort: Option<String>,
    /// Set when the whole body was unusable (not when one question errored).
    pub fatal: Option<String>,
}

fn question_error(v: &Value) -> Option<String> {
    match v.get("error") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(o)) => o
            .get("message")
            .and_then(|m| m.as_str())
            .or_else(|| o.get("type").and_then(|m| m.as_str()))
            .map(|s| s.to_string())
            .or_else(|| Some(v.to_string())),
        Some(other) => Some(other.to_string()),
        None => None,
    }
}

/// Parse a 200 response body. A per-question `"error"` (e.g. a length overflow
/// on one question) makes only that field `None`; the others still parse.
pub fn parse_answers(body: &Value) -> RawAnswers {
    let mut out = RawAnswers::default();
    if let Some(err) = body.get("error").and_then(question_error) {
        out.fatal = Some(err);
        return out;
    }
    let Some(answers) = body.get("answers").and_then(|a| a.as_object()) else {
        out.fatal = Some("missing answers".into());
        return out;
    };
    if let Some(v) = answers.get(QUESTION_NEEDS_ESCALATION) {
        if question_error(v).is_none() {
            out.needs_escalation = v.get("noul").and_then(|n| n.as_f64()).map(|n| n as f32);
        }
    }
    if let Some(v) = answers.get(QUESTION_TOOL_TIER) {
        if question_error(v).is_none() {
            out.tool_tier = v.get("choice").and_then(|c| c.as_str()).map(|s| s.to_string());
            out.full_prob = v
                .get("probabilities")
                .and_then(|p| p.get("full"))
                .and_then(|p| p.as_f64())
                .map(|p| p as f32);
        }
    }
    if let Some(v) = answers.get(QUESTION_INITIAL_EFFORT) {
        if question_error(v).is_none() {
            out.initial_effort = v.get("choice").and_then(|c| c.as_str()).map(|s| s.to_string());
        }
    }
    out
}

/// Apply routing policy to raw answers, honoring configurable thresholds.
pub fn decide(cfg: &DecisionConfig, esc: &EscalationConfig, raw: &RawAnswers) -> DecisionResult {
    // tool_tier: missing/errored/unrecognized -> "full"; "basic" is promoted to
    // "full" when the full probability reaches `full_tools_promote_prob`.
    let tier = match raw.tool_tier.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("none") => ToolTier::None,
        Some("basic") => {
            let p = raw.full_prob.unwrap_or(0.0);
            if p >= cfg.full_tools_promote_prob { ToolTier::Full } else { ToolTier::Basic }
        }
        Some("full") | _ => ToolTier::Full,
    };
    // initial_effort: accept only values present in reasoning_effort_levels;
    // otherwise fall back to the configured default.
    let levels: Vec<&str> = esc
        .reasoning_effort_levels
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let effort = if levels.is_empty() {
        None
    } else {
        let raw_choice = raw.initial_effort.as_deref().map(str::trim);
        let valid = raw_choice.filter(|c| levels.iter().any(|l| l.eq_ignore_ascii_case(c)));
        let chosen = valid
            .map(|s| s.to_string())
            .unwrap_or_else(|| esc.default_reasoning_effort.trim().to_string());
        let chosen = if chosen.is_empty() || !levels.iter().any(|l| l.eq_ignore_ascii_case(&chosen)) {
            levels[0].to_string()
        } else {
            levels.iter().find(|l| l.eq_ignore_ascii_case(&chosen)).unwrap().to_string()
        };
        Some(chosen)
    };
    DecisionResult {
        needs_escalation: raw.needs_escalation,
        tool_tier: Some(tier),
        tool_tier_full_prob: raw.full_prob,
        initial_effort: effort,
    }
}

/// One gate run's outcome for logs, UI and routing.
#[derive(Clone, Debug, PartialEq)]
pub struct GateReport {
    pub action: GateAction,
    pub result: DecisionResult,
    pub model: String,
    pub latency_ms: f64,
    pub images: usize,
    pub error: Option<String>,
    pub timed_out: bool,
    /// True when the decision server could not be reached at all; the probe
    /// cache is invalidated then.
    pub connection_failed: bool,
    pub probe: ProbeStatus,
    /// Raw gate request state, questions and response body for lossless audit
    /// (None when the gate was skipped or no request was built).
    pub raw_state: Option<String>,
    pub raw_questions: Option<Value>,
    pub raw_response: Option<Value>,
}

impl GateReport {
    fn degraded(
        action: GateAction,
        model: impl Into<String>,
        probe: ProbeStatus,
        error: impl Into<String>,
        latency_ms: f64,
        connection_failed: bool,
        timed_out: bool,
    ) -> Self {
        Self {
            action,
            result: DecisionResult { needs_escalation: None, tool_tier: Some(ToolTier::Full), tool_tier_full_prob: None, initial_effort: None },
            model: model.into(),
            latency_ms,
            images: 0,
            error: Some(error.into()),
            timed_out,
            connection_failed,
            probe,
            raw_state: None,
            raw_questions: None,
            raw_response: None,
        }
    }
}

/// Parse the models probe body. When `wanted` is empty, the first listed id is
/// accepted only if `cfg.allow_auto_pick_model` is set.
pub fn parse_probe(cfg: &DecisionConfig, body: &Value) -> ProbeReport {
    let ids: Vec<String> = body
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e.get("id").and_then(|i| i.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let wanted = cfg.model.trim();
    if ids.is_empty() {
        return ProbeReport {
            status: ProbeStatus::Missing,
            model: String::new(),
            error: Some("no decision model loaded".into()),
        };
    }
    if wanted.is_empty() {
        if cfg.allow_auto_pick_model {
            return ProbeReport { status: ProbeStatus::Ready, model: ids[0].clone(), error: None };
        }
        return ProbeReport {
            status: ProbeStatus::Missing,
            model: String::new(),
            error: Some("decision model is not configured".into()),
        };
    }
    if ids.iter().any(|id| id == wanted) {
        ProbeReport { status: ProbeStatus::Ready, model: wanted.to_string(), error: None }
    } else {
        ProbeReport {
            status: ProbeStatus::Missing,
            model: wanted.to_string(),
            error: Some(format!("configured model is not loaded (have: {})", ids.join(","))),
        }
    }
}

/// One log line for a probe.
pub fn log_probe(cfg: &DecisionConfig, probe: &ProbeReport) -> String {
    let host = crate::escalation::host_of(&decision_url(cfg));
    let model = if probe.model.trim().is_empty() { decision_label(cfg) } else { probe.model.trim().to_string() };
    let err = error_token(probe.error.as_deref());
    format!(
        "decision probe: host={host} model={model} status={} err={err}",
        probe.status.as_str(),
    )
}

/// One log line for a gate run.
pub fn log_gate(report: &GateReport) -> String {
    let r = &report.result;
    let prob = r.needs_escalation.map(|p| format!("{p:.3}")).unwrap_or_else(|| "-".into());
    let tier = r.tool_tier.map(|t| t.as_str().to_string()).unwrap_or_else(|| "-".into());
    let full_prob = r.tool_tier_full_prob.map(|p| format!("{p:.3}")).unwrap_or_else(|| "-".into());
    let effort = r.initial_effort.clone().unwrap_or_else(|| "none".into());
    let model = if report.model.trim().is_empty() { "-".to_string() } else { report.model.clone() };
    let err = error_token(report.error.as_deref());
    format!(
        "decision gate: model={model} latency_ms={:.0} needs_escalation={prob} tool_tier={tier} full_prob={full_prob} initial_effort={effort} images={} action={} err={err}",
        report.latency_ms,
        report.images,
        report.action.as_str(),
    )
}

fn error_token(err: Option<&str>) -> String {
    match err {
        Some(e) if !e.trim().is_empty() => {
            let t: String = e.split_whitespace().collect::<Vec<_>>().join("_");
            sanitize_token(&t)
        }
        _ => "none".into(),
    }
}

/// HTTP client for the decision endpoint (probe + one gate request).
#[derive(Clone)]
pub struct DecisionClient {
    client: reqwest::Client,
    cfg: DecisionConfig,
    api_key: Option<String>,
}

impl DecisionClient {
    pub fn new(cfg: &DecisionConfig) -> Result<Self, String> {
        crate::ensure_tls_provider();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(cfg.timeout_ms.clamp(20, 400)))
            .tcp_nodelay(true)
            .no_proxy()
            .build()
            .map_err(|e| format!("decision HTTP client: {e}"))?;
        let api_key = cfg
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|var| std::env::var(var).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Ok(Self { client, cfg: cfg.clone(), api_key })
    }

    fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        let mut b = self.client.request(method, url);
        if let Some(k) = &self.api_key {
            b = b.bearer_auth(k);
        }
        b
    }

    /// GET the models list (if a models endpoint is configured).
    pub async fn probe(&self) -> ProbeReport {
        if self.cfg.models_endpoint.trim().is_empty() {
            // No readiness probe: trust configuration.
            return ProbeReport {
                status: if self.cfg.model.trim().is_empty() && !self.cfg.allow_auto_pick_model {
                    ProbeStatus::Missing
                } else {
                    ProbeStatus::Ready
                },
                model: self.cfg.model.trim().to_string(),
                error: None,
            };
        }
        let url = decision_models_url(&self.cfg);
        let timeout = Duration::from_millis(self.cfg.timeout_ms.max(1));
        let resp = match tokio::time::timeout(timeout, self.request(reqwest::Method::GET, &url).send()).await {
            Err(_) => return ProbeReport::error("probe timed out"),
            Ok(Err(e)) => return ProbeReport::error(format!("probe request failed: {e}")),
            Ok(Ok(r)) => r,
        };
        let status = resp.status();
        if !status.is_success() {
            return ProbeReport::error(format!("probe HTTP {}", status.as_u16()));
        }
        match resp.json::<Value>().await {
            Ok(v) => parse_probe(&self.cfg, &v),
            Err(e) => ProbeReport::error(format!("probe body: {e}")),
        }
    }

    /// POST one decision request. Returns the parsed body, or a message plus
    /// `(timed_out, connection_failed)` classification.
    pub async fn ask(&self, payload: &Value) -> Result<Value, (String, bool, bool)> {
        let url = decision_url(&self.cfg);
        let timeout = Duration::from_millis(self.cfg.timeout_ms.max(1));
        let fut = self.request(reqwest::Method::POST, &url).json(payload).send();
        let resp = match tokio::time::timeout(timeout, fut).await {
            Err(_) => return Err(("decision timed out".into(), true, false)),
            Ok(Err(e)) => {
                let msg = if e.is_connect() {
                    "connection failed or refused".to_string()
                } else if e.is_timeout() {
                    "connection timed out".to_string()
                } else {
                    format!("request failed: {e}")
                };
                return Err((msg, false, true));
            }
            Ok(Ok(r)) => r,
        };
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail: String = body.chars().take(200).collect();
            let conn = matches!(status.as_u16(), 502 | 503 | 504);
            return Err((format!("HTTP {}: {}", status.as_u16(), detail.trim()), false, conn));
        }
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => return Err((format!("decision body: {e}"), false, true)),
        };
        serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| (format!("invalid JSON: {e}"), false, false))
    }
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Run the gate for one turn: cached probe (refreshed on failure), ask, parse,
/// decide. `breaker_open` short-circuits to `BreakerSkip` without any network
/// I/O. The caller records the updated probe cache when `record` is true.
pub async fn run_gate(
    cfg: &DecisionConfig,
    esc: &EscalationConfig,
    cache: &mut ProbeCache,
    messages: &[ChatMessage],
    breaker_open: bool,
) -> GateReport {
    let started = Instant::now();
    if breaker_open {
        return GateReport::degraded(
            GateAction::BreakerSkip,
            decision_label(cfg),
            cache.last.as_ref().map(|p| p.status).unwrap_or(ProbeStatus::Missing),
            "escalation breaker open",
            elapsed_ms(started),
            false,
            false,
        );
    }
    if cfg.model.trim().is_empty() && !cfg.allow_auto_pick_model {
        return GateReport::degraded(
            GateAction::DegradeFull,
            decision_label(cfg),
            ProbeStatus::Missing,
            "decision model is not configured",
            elapsed_ms(started),
            false,
            false,
        );
    }
    let client = match DecisionClient::new(cfg) {
        Ok(c) => c,
        Err(e) => {
            return GateReport::degraded(GateAction::DegradeFull, decision_label(cfg), ProbeStatus::Error, e, elapsed_ms(started), true, false);
        }
    };
    if !cache.is_fresh(Instant::now(), cfg.probe_interval_s) {
        let probe = client.probe().await;
        cache.record(probe, Instant::now());
    }
    let probe = cache.last.clone().unwrap_or_else(|| ProbeReport {
        status: ProbeStatus::Error,
        model: String::new(),
        error: Some("no probe result".into()),
    });
    if probe.status != ProbeStatus::Ready {
        let status = probe.status;
        let err = probe.error.clone().unwrap_or_else(|| status.as_str().to_string());
        let conn = status == ProbeStatus::Error;
        if conn {
            cache.invalidate();
        }
        return GateReport::degraded(
            GateAction::DegradeFull,
            if probe.model.is_empty() { decision_label(cfg) } else { probe.model.clone() },
            status,
            err,
            elapsed_ms(started),
            conn,
            false,
        );
    }
    let req = build_request(cfg, esc, messages);
    let raw_state = req
        .payload
        .get("state")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let raw_questions = req.payload.get("questions").cloned();
    let model = if probe.model.trim().is_empty() { cfg.model.trim().to_string() } else { probe.model.clone() };
    match client.ask(&req.payload).await {
        Err((msg, timed_out, connection_failed)) => {
            if connection_failed {
                cache.invalidate();
            }
            let mut rep = GateReport::degraded(
                GateAction::DegradeFull,
                model,
                probe.status,
                msg,
                elapsed_ms(started),
                connection_failed,
                timed_out,
            );
            rep.images = req.images;
            rep.raw_state = raw_state;
            rep.raw_questions = raw_questions;
            rep
        }
        Ok(body) => {
            let raw = parse_answers(&body);
            if let Some(fatal) = raw.fatal.clone() {
                let mut rep = GateReport::degraded(
                    GateAction::DegradeFull,
                    model,
                    probe.status,
                    fatal,
                    elapsed_ms(started),
                    false,
                    false,
                );
                rep.images = req.images;
                rep.raw_state = raw_state;
                rep.raw_questions = raw_questions;
                return rep;
            }
            let result = decide(cfg, esc, &raw);
            let escalate = result
                .needs_escalation
                .map(|p| p >= cfg.escalate_threshold)
                .unwrap_or(false);
            GateReport {
                action: if escalate { GateAction::Escalate } else { GateAction::Primary },
                result,
                model,
                latency_ms: elapsed_ms(started),
                images: req.images,
                error: None,
                timed_out: false,
                connection_failed: false,
                probe: probe.status,
                raw_state,
                raw_questions,
                raw_response: Some(body),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DecisionConfig, EscalationConfig};

    fn user(text: &str) -> ChatMessage {
        ChatMessage::user(text)
    }

    #[test]
    fn state_is_compact_char_bounded_and_excludes_tools_and_system() {
        let mut cfg = DecisionConfig::default();
        cfg.max_state_chars = 200;
        let msgs = vec![
            user(&"old ".repeat(80)),
            ChatMessage::assistant("old answer"),
            user("new question"),
        ];
        let mut buf = String::new();
        build_state_into(&cfg, &msgs, &mut buf);
        assert!(buf.ends_with("User: new question"), "{buf:?}");
        assert!(buf.chars().count() <= 200);
        // Reusable buffer: a second call overwrites, never appends.
        build_state_into(&cfg, &[user("q"), ChatMessage::tool("id1", "tool output")], &mut buf);
        assert_eq!(buf, "User: q");

        // Multi-byte cut stays on a char boundary.
        let mut c2 = DecisionConfig::default();
        c2.max_state_chars = 205;
        let s = build_state(&c2, &[user(&"é".repeat(400))]);
        assert!(s.chars().count() <= 205);
        assert!(s.starts_with("User: é"));
    }

    #[test]
    fn request_is_built_strictly_from_config() {
        let mut cfg = DecisionConfig::default();
        cfg.model = "mock-decision".into();
        let mut esc = EscalationConfig::default();
        let mut u = ChatMessage::user("what is the tension?");
        let png = ImageAttachment { mime: "image/png".into(), data_b64: "iVBORw0KGgo=".into(), width: 10, height: 10, label: None };
        let gif = ImageAttachment { mime: "image/gif".into(), data_b64: "R0lGOD".into(), width: 10, height: 10, label: None };
        u.images = vec![png.clone(), gif];
        let req = build_request(&cfg, &esc, &[u]);
        let v = &req.payload;
        assert_eq!(v["state"], "User: what is the tension?");
        assert_eq!(v["model"], "mock-decision");
        assert_eq!(v["questions"]["needs_escalation"]["type"], "noul");
        assert_eq!(v["questions"]["needs_escalation"]["instructions"], cfg.questions.needs_escalation);
        assert_eq!(v["questions"]["tool_tier"]["type"], "choice");
        assert_eq!(v["questions"]["tool_tier"]["criteria"].as_object().unwrap().len(), 3);
        // Effort criteria keys come strictly from reasoning_effort_levels.
        let crit = v["questions"]["initial_effort"]["criteria"].as_object().unwrap();
        assert_eq!(crit.len(), 3);
        assert!(crit.contains_key("low") && crit.contains_key("medium") && crit.contains_key("high"));
        assert_eq!(v["media"].as_array().unwrap().len(), 1);
        assert_eq!(v["media"][0]["data"], png.data_url());
        assert_eq!(req.images, 1);

        // Custom prompts, criteria and levels all flow through.
        cfg.questions.needs_escalation = "Escalate?".into();
        cfg.questions.tool_tier.criteria.clear();
        cfg.questions.tool_tier.criteria.insert("only".into(), "Just one".into());
        esc.reasoning_effort_levels = vec!["fast".into(), "deep".into()];
        esc.reasoning_effort_param = None; // no effort param -> question omitted
        cfg.include_images = false;
        let mut u2 = ChatMessage::user("x");
        u2.images = vec![png];
        let req2 = build_request(&cfg, &esc, &[u2]);
        assert_eq!(req2.payload["questions"]["needs_escalation"]["instructions"], "Escalate?");
        assert!(req2.payload["questions"]["initial_effort"].is_null());
        assert!(req2.payload.get("media").is_none());
        assert_eq!(req2.payload["questions"]["tool_tier"]["criteria"].as_object().unwrap().len(), 1);
        // Empty levels also omit the effort question.
        let mut e2 = EscalationConfig::default();
        e2.reasoning_effort_levels.clear();
        assert!(build_request(&cfg, &e2, &[user("y")]).payload["questions"]["initial_effort"].is_null());
    }

    #[test]
    fn answers_parse_per_question_and_tolerate_partial_errors() {
        let body = json!({
            "answers": {
                "needs_escalation": {"type": "noul", "noul": 0.72},
                "tool_tier": {"type": "choice", "choice": "basic", "probabilities": {"basic": 0.7, "full": 0.25}},
                "initial_effort": {"type": "choice", "choice": "medium"}
            }
        });
        let r = parse_answers(&body);
        assert!(r.fatal.is_none());
        assert!((r.needs_escalation.unwrap() - 0.72).abs() < 1e-5);
        assert_eq!(r.tool_tier.as_deref(), Some("basic"));
        assert!((r.full_prob.unwrap() - 0.25).abs() < 1e-5);

        // A per-question error only nulls that field.
        let partial = json!({"answers": {
            "needs_escalation": {"error": "max_length_exceeded"},
            "tool_tier": {"choice": "full"},
            "initial_effort": {"choice": "deep"}
        }});
        let r = parse_answers(&partial);
        assert!(r.fatal.is_none());
        assert!(r.needs_escalation.is_none());
        assert_eq!(r.tool_tier.as_deref(), Some("full"));
        assert_eq!(r.initial_effort.as_deref(), Some("deep"));

        // Top-level error / missing answers is fatal.
        assert!(parse_answers(&json!({"error": "boom"})).fatal.is_some());
        assert!(parse_answers(&json!({"usage": {}})).fatal.is_some());
    }

    #[test]
    fn decide_promotes_basic_to_full_and_validates_effort() {
        let cfg = DecisionConfig::default();
        let esc = EscalationConfig::default();
        let raw = |tier: Option<&str>, fp: Option<f32>, eff: Option<&str>| RawAnswers {
            needs_escalation: Some(0.1),
            tool_tier: tier.map(|s| s.to_string()),
            full_prob: fp,
            initial_effort: eff.map(|s| s.to_string()),
            fatal: None,
        };
        // basic + full prob below threshold -> Basic
        assert_eq!(decide(&cfg, &esc, &raw(Some("basic"), Some(0.2), None)).tool_tier, Some(ToolTier::Basic));
        // basic + full prob at/above threshold -> Full
        assert_eq!(decide(&cfg, &esc, &raw(Some("basic"), Some(0.30), None)).tool_tier, Some(ToolTier::Full));
        // missing / errored / unknown -> Full
        assert_eq!(decide(&cfg, &esc, &raw(None, None, None)).tool_tier, Some(ToolTier::Full));
        assert_eq!(decide(&cfg, &esc, &raw(Some("weird"), None, None)).tool_tier, Some(ToolTier::Full));
        assert_eq!(decide(&cfg, &esc, &raw(Some("none"), Some(0.99), None)).tool_tier, Some(ToolTier::None));
        // effort accepts only configured levels, else the default.
        assert_eq!(decide(&cfg, &esc, &raw(None, None, Some("low"))).initial_effort.as_deref(), Some("low"));
        assert_eq!(decide(&cfg, &esc, &raw(None, None, Some("deep"))).initial_effort.as_deref(), Some("high"));
        assert_eq!(decide(&cfg, &esc, &raw(None, None, None)).initial_effort.as_deref(), Some("high"));
        // Configurable threshold is honored.
        let mut c2 = cfg.clone();
        c2.full_tools_promote_prob = 0.9;
        assert_eq!(decide(&c2, &esc, &raw(Some("basic"), Some(0.30), None)).tool_tier, Some(ToolTier::Basic));
        // No levels configured -> no effort.
        let mut e2 = esc.clone();
        e2.reasoning_effort_levels.clear();
        assert_eq!(decide(&cfg, &e2, &raw(None, None, Some("low"))).initial_effort, None);
    }

    #[test]
    fn probe_requires_explicit_model_unless_auto_pick_is_enabled() {
        let body = json!({"object":"list","data":[{"id":"mock-decision","object":"model","api":"systemone"}]});
        let mut cfg = DecisionConfig::default();
        cfg.model = "mock-decision".into();
        let r = parse_probe(&cfg, &body);
        assert_eq!(r.status, ProbeStatus::Ready);
        assert_eq!(r.model, "mock-decision");

        cfg.model = "absent".into();
        let r = parse_probe(&cfg, &body);
        assert_eq!(r.status, ProbeStatus::Missing);
        assert!(r.error.as_deref().unwrap().contains("not loaded"), "error: {:?}", r.error);

        cfg.model = String::new();
        assert_eq!(parse_probe(&cfg, &body).status, ProbeStatus::Missing);
        cfg.allow_auto_pick_model = true;
        let r = parse_probe(&cfg, &body);
        assert_eq!(r.status, ProbeStatus::Ready);
        assert_eq!(r.model, "mock-decision");
        assert_eq!(parse_probe(&cfg, &json!({"data": []})).status, ProbeStatus::Missing);
    }

    #[test]
    fn log_lines_use_configured_ids_and_no_secrets() {
        let cfg = DecisionConfig::default();
        let probe = ProbeReport { status: ProbeStatus::Ready, model: "mock-decision".into(), error: None };
        assert_eq!(
            log_probe(&cfg, &probe),
            "decision probe: host=127.0.0.1:8080 model=mock-decision status=ready err=none"
        );
        let rep = GateReport {
            action: GateAction::Escalate,
            result: DecisionResult {
                needs_escalation: Some(0.812),
                tool_tier: Some(ToolTier::Basic),
                tool_tier_full_prob: Some(0.25),
                initial_effort: Some("high".into()),
            },
            model: "mock-decision".into(),
            latency_ms: 412.0,
            images: 2,
            error: None,
            timed_out: false,
            connection_failed: false,
            probe: ProbeStatus::Ready,
            raw_state: None,
            raw_questions: None,
            raw_response: None,
        };
        assert_eq!(
            log_gate(&rep),
            "decision gate: model=mock-decision latency_ms=412 needs_escalation=0.812 tool_tier=basic full_prob=0.250 initial_effort=high images=2 action=escalate err=none"
        );
        let d = GateReport::degraded(GateAction::DegradeFull, "mock-decision", ProbeStatus::Error, "probe timed out", 1.0, true, true);
        assert!(log_gate(&d).ends_with("action=degrade_full err=probe_timed_out"));
    }

    #[test]
    fn probe_cache_intervals_and_invalidation() {
        let mut cache = ProbeCache::default();
        let now = Instant::now();
        assert!(!cache.is_fresh(now, 30));
        let ready = ProbeReport { status: ProbeStatus::Ready, model: "m".into(), error: None };
        cache.record(ready.clone(), now);
        assert!(cache.is_fresh(now, 30));
        cache.invalidate();
        assert!(!cache.is_fresh(now, 30));
        cache.invalidate_report();
        assert!(cache.last.is_none());
    }

    // -------------------------------------------------- live gate (mock HTTP)

    /// A tiny scripted HTTP server: each accepted connection reads one request
    /// and replies with the next scripted `(status, body)`, then closes.
    fn mock_gate(
        script: Vec<(u16, String, u64)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body, delay_ms) in script {
                let Ok((mut sock, _)) = listener.accept() else { break };
                let mut buf = vec![0u8; 65536];
                let mut req = Vec::new();
                // Read until the headers and the full content-length body arrive.
                loop {
                    let n = sock.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&req[..pos]).to_ascii_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                            .unwrap_or(0);
                        if req.len() >= pos + 4 + len {
                            break;
                        }
                    }
                }
                seen.push(String::from_utf8_lossy(&req).to_string());
                if delay_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                if status == 0 {
                    // Drop the connection without a response.
                    continue;
                }
                let reason = if status == 200 { "OK" } else { "ERR" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
            seen
        });
        (format!("http://{addr}"), handle)
    }

    fn models_body(ids: &[&str]) -> String {
        let data: Vec<Value> = ids
            .iter()
            .map(|id| json!({"id": id, "object": "model"}))
            .collect();
        json!({"object": "list", "data": data}).to_string()
    }

    fn gate_cfg(base: &str) -> (DecisionConfig, EscalationConfig) {
        let mut cfg = DecisionConfig::default();
        cfg.enabled = true;
        cfg.model = "mock-decision".into();
        cfg.base_url = base.into();
        cfg.probe_interval_s = 30;
        cfg.timeout_ms = 2000;
        let mut esc = EscalationConfig::default();
        esc.enabled = true;
        esc.model = "mock-escalation".into();
        (cfg, esc)
    }

    #[tokio::test]
    async fn gate_happy_path_escalates_with_promoted_tier_and_valid_effort() {
        let answer = json!({
            "answers": {
                "needs_escalation": {"noul": 0.91},
                "tool_tier": {"choice": "basic", "probabilities": {"none": 0.05, "basic": 0.45, "full": 0.50}},
                "initial_effort": {"choice": "high"}
            }
        })
        .to_string();
        let (base, handle) = mock_gate(vec![(200, models_body(&["mock-decision"]), 0), (200, answer, 0)]);
        let (cfg, esc) = gate_cfg(&base);
        let mut cache = ProbeCache::default();
        let rep = run_gate(&cfg, &esc, &mut cache, &[user("solve the truss problem")], false).await;
        assert_eq!(rep.action, GateAction::Escalate);
        assert_eq!(rep.error, None);
        assert_eq!(rep.probe, ProbeStatus::Ready);
        // basic promoted to full at the configured threshold (0.50 >= 0.30).
        assert_eq!(rep.result.tool_tier, Some(ToolTier::Full));
        assert_eq!(rep.result.initial_effort.as_deref(), Some("high"));
        let seen = handle.join().unwrap();
        assert_eq!(seen.len(), 2, "one probe plus one gate POST");
        assert!(seen[0].starts_with("GET /v1/systemone/models"));
        assert!(seen[1].starts_with("POST /v1/systemone "));
        // The single gate POST carries the configured model and state only.
        assert!(seen[1].contains("mock-decision"));
        assert!(!seen[1].contains("chat/completions"));
    }

    #[tokio::test]
    async fn gate_degrades_to_primary_full_on_5xx_and_timeout() {
        // HTTP 500 on the gate POST.
        let (base, handle) = mock_gate(vec![
            (200, models_body(&["mock-decision"]), 0),
            (500, "{\"error\":\"boom\"}".into(), 0),
        ]);
        let (cfg, esc) = gate_cfg(&base);
        let mut cache = ProbeCache::default();
        let rep = run_gate(&cfg, &esc, &mut cache, &[user("hello")], false).await;
        assert_eq!(rep.action, GateAction::DegradeFull);
        assert_eq!(rep.result.tool_tier, Some(ToolTier::Full));
        let _ = handle.join();

        // Timeout: the gate answers after the configured timeout.
        let (base, handle) = mock_gate(vec![
            (200, models_body(&["mock-decision"]), 0),
            (200, "{}".into(), 400),
        ]);
        let (mut cfg, esc) = gate_cfg(&base);
        cfg.timeout_ms = 60;
        let mut cache = ProbeCache::default();
        let rep = run_gate(&cfg, &esc, &mut cache, &[user("hello")], false).await;
        assert_eq!(rep.action, GateAction::DegradeFull);
        assert!(rep.timed_out, "timeout must be flagged: {rep:?}");
        assert_eq!(rep.result.tool_tier, Some(ToolTier::Full));
        let _ = handle.join();
    }

    #[tokio::test]
    async fn gate_degrades_when_the_configured_model_is_missing_or_breaker_is_open() {
        let (base, handle) = mock_gate(vec![(200, models_body(&["some-other-model"]), 0)]);
        let (cfg, esc) = gate_cfg(&base);
        let mut cache = ProbeCache::default();
        let rep = run_gate(&cfg, &esc, &mut cache, &[user("hello")], false).await;
        assert_eq!(rep.action, GateAction::DegradeFull);
        assert_eq!(rep.probe, ProbeStatus::Missing);
        assert_eq!(rep.result.tool_tier, Some(ToolTier::Full));
        let _ = handle.join();

        // Breaker open: no HTTP at all, route straight to primary with tier full.
        let (cfg, esc) = gate_cfg("http://127.0.0.1:9");
        let mut cache = ProbeCache::default();
        let rep = run_gate(&cfg, &esc, &mut cache, &[user("hello")], true).await;
        assert_eq!(rep.action, GateAction::BreakerSkip);
        assert_eq!(rep.result.tool_tier, Some(ToolTier::Full));
    }

    #[tokio::test]
    async fn gate_ignores_invalid_effort_and_tolerates_per_question_errors() {
        let answer = json!({
            "answers": {
                "needs_escalation": {"noul": 0.10},
                "tool_tier": {"error": {"type": "length", "message": "truncated"}},
                "initial_effort": {"choice": "ultra"}
            }
        })
        .to_string();
        let (base, handle) = mock_gate(vec![(200, models_body(&["mock-decision"]), 0), (200, answer, 0)]);
        let (cfg, esc) = gate_cfg(&base);
        let mut cache = ProbeCache::default();
        let rep = run_gate(&cfg, &esc, &mut cache, &[user("hello")], false).await;
        assert_eq!(rep.action, GateAction::Primary);
        // Errored tier defaults to full; an unknown effort falls back to the default.
        assert_eq!(rep.result.tool_tier, Some(ToolTier::Full));
        assert_eq!(rep.result.initial_effort.as_deref(), Some("high"));
        let _ = handle.join();
    }
}
