//! Per-turn compute and hop attribution.
//!
//! A compact `RoutingTrace` is recorded on every assistant turn: which role
//! answered (primary vs escalation), the configured display label and model
//! id, the model id the backend actually reported in its response/SSE
//! `model` field (flagged when it differs from the configured one), the
//! reasoning effort sent, any fallback/offline marker, the hop chain, the
//! tools actually attached on the final call, the decision-gate evaluation
//! (or the reason it was skipped), a short timeline of events, TTFT/total ms
//! and the tool calls executed.
//!
//! Collection is cheap: fields are plain scalars/short strings recorded on the
//! UI thread once per turn event, and all display/log strings are formatted
//! lazily by `badge()`, `gate_summary()`, `timeline_lines()` and
//! `log_line()`. No model, vendor or host name is hardcoded; everything comes
//! from configuration or from the live backend response.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::{ChatMessage, Role};

/// Gate evaluation (or skip) attached to one turn's trace.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateTrace {
    /// Set when the gate did not run for this turn: `disabled`,
    /// `sticky_escalation`, `breaker_open`, `manual_retry`.
    pub skipped: Option<String>,
    /// Configured gate display label / model id.
    pub model: String,
    pub latency_ms: Option<u64>,
    pub needs_escalation: Option<f32>,
    pub escalate_threshold: Option<f32>,
    pub tool_tier: Option<String>,
    pub full_prob: Option<f32>,
    pub full_tools_promote_prob: Option<f32>,
    pub initial_effort: Option<String>,
    pub effort_levels: Vec<String>,
    /// Resulting action: `primary`, `escalate`, `promote_full`, `degrade_full`
    /// or `err=<token>`.
    pub action: String,
    pub error: Option<String>,
}

fn fmt_prob(p: Option<f32>) -> Option<String> {
    p.map(|v| format!("{v:.2}"))
}

/// Turn a stored code token (for example `connect_refused`) into wording a
/// person can read without knowing the log format.
pub fn human_phrase(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "-".to_string();
    }
    let parts: Vec<String> = trimmed
        .split(':')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| match part {
            "connect_refused" => "connection refused".to_string(),
            "tls_failed" => "TLS handshake failed".to_string(),
            "connect_timeout" => "connection timed out".to_string(),
            "first_token_timeout" => "no first token in time".to_string(),
            "request_timeout" | "stream_idle_timeout" => "timed out".to_string(),
            "stream_error" => "stream error".to_string(),
            "http_5xx" => "server error".to_string(),
            "http_4xx" => "request rejected".to_string(),
            "sticky_escalation" => "chat pinned to escalation".to_string(),
            "breaker_open" => "escalation backend unavailable".to_string(),
            "manual_retry" => "manual retry".to_string(),
            "disabled" => "off".to_string(),
            "primary" => "local".to_string(),
            "escalation" => "escalated".to_string(),
            "request_more_tools" => "more tools requested".to_string(),
            "return_to_primary" => "returned to local".to_string(),
            other => {
                let spaced = other.replace('_', " ");
                spaced.split_whitespace().collect::<Vec<_>>().join(" ")
            }
        })
        .collect();
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(" — ")
    }
}

fn fmt_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

fn humanize_hop(hop: &str) -> String {
    let cleaned = hop.trim();
    let (path, reason) = if let Some(i) = cleaned.find("(reason=") {
        let close = cleaned[i..].find(')').map(|e| i + e).unwrap_or(cleaned.len());
        (&cleaned[..i], Some(&cleaned[i + 8..close]))
    } else if let Some(i) = cleaned.find("(fallback reason=") {
        let close = cleaned[i..].find(')').map(|e| i + e).unwrap_or(cleaned.len());
        (&cleaned[..i], Some(&cleaned[i + 17..close]))
    } else {
        (cleaned, None)
    };
    let path = path
        .replace("request_more_tools", "more tools requested")
        .replace("primary", "local")
        .replace("escalation", "escalated")
        .replace(" -> ", " → ")
        .replace("->", "→")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match reason {
        Some(r) if !r.trim().is_empty() => format!("{path} — {}", human_phrase(r)),
        _ => path,
    }
}

/// Compact one-line gate chip, e.g.
/// `gate: esc 0.77 · full 0.80 · high · 61 ms` or
/// `gate: skipped (sticky_escalation)`.
pub fn gate_summary(gate: &GateTrace) -> String {
    if let Some(reason) = gate.skipped.as_deref().filter(|s| !s.trim().is_empty()) {
        return format!("gate: skipped ({reason})");
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(v) = gate.needs_escalation {
        parts.push(format!("esc {v:.2}"));
    }
    if let Some(v) = gate.full_prob {
        parts.push(format!("full {v:.2}"));
    }
    if let Some(e) = gate.initial_effort.as_deref().filter(|s| !s.trim().is_empty()) {
        parts.push(e.to_string());
    }
    if let Some(ms) = gate.latency_ms {
        parts.push(format!("{ms} ms"));
    } else if let Some(a) = gate.action.as_str().strip_prefix("err=") {
        parts.push(format!("err={a}"));
    }
    if let Some(err) = gate.error.as_deref().filter(|s| !s.trim().is_empty()) {
        if gate.latency_ms.is_some() {
            parts.push(format!("err={err}"));
        }
    }
    if parts.is_empty() {
        if !gate.action.is_empty() {
            parts.push(gate.action.clone());
        } else {
            parts.push("skipped".to_string());
        }
    }
    format!("gate: {}", parts.join(" · "))
}

impl GateTrace {
    /// Full question-by-question breakdown for the expanded view and the log.
    pub fn detail_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(reason) = self.skipped.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("skipped: {reason}"));
            return out;
        }
        out.push(format!("model: {}", if self.model.trim().is_empty() { "-" } else { self.model.trim() }));
        if let Some(ms) = self.latency_ms {
            out.push(format!("latency: {ms} ms"));
        }
        let esc = match (self.needs_escalation, self.escalate_threshold) {
            (Some(v), Some(t)) => format!("needs_escalation = {v:.3} (threshold {t:.3}) -> {}", if v >= t { "at/over" } else { "under" }),
            (Some(v), None) => format!("needs_escalation = {v:.3}"),
            _ => "needs_escalation = -".to_string(),
        };
        out.push(esc);
        let tier = match (&self.tool_tier, self.full_prob, self.full_tools_promote_prob) {
            (Some(t), Some(p), Some(th)) => format!("tool_tier = {t} (full_prob {p:.3}, promote at {th:.3})"),
            (Some(t), Some(p), None) => format!("tool_tier = {t} (full_prob {p:.3})"),
            (Some(t), _, _) => format!("tool_tier = {t}"),
            _ => "tool_tier = -".to_string(),
        };
        out.push(tier);
        let effort = match self.initial_effort.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(e) => {
                if self.effort_levels.is_empty() {
                    format!("initial_effort = {e}")
                } else {
                    let allowed = self.effort_levels.iter().any(|l| l.trim() == e.trim());
                    format!("initial_effort = {e} (allowed: {}; {})", self.effort_levels.join(","), if allowed { "ok" } else { "not allowed" })
                }
            }
            None => "initial_effort = -".to_string(),
        };
        out.push(effort);
        if !self.action.is_empty() {
            out.push(format!("action: {}", self.action));
        }
        if let Some(err) = self.error.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("error: {err}"));
        }
        out
    }

    fn human_action(&self) -> String {
        match self.action.trim() {
            "primary" => "stayed local".to_string(),
            "escalate" => "routed to escalation".to_string(),
            "promote_full" => "switched to full tools".to_string(),
            "degrade_full" => "kept basic tools".to_string(),
            "breaker_skip" | "breaker_open" => "stayed local (escalation unavailable)".to_string(),
            "" => "no decision".to_string(),
            other if other.starts_with("err=") => "error".to_string(),
            other => human_phrase(other),
        }
    }

    /// Short, plain-language summary shown on an answer and in the live row.
    pub fn human_summary(&self) -> String {
        if let Some(reason) = self.skipped.as_deref().filter(|s| !s.trim().is_empty()) {
            return format!("Gate skipped — {}", human_phrase(reason));
        }
        if let Some(err) = self.error.as_deref().filter(|s| !s.trim().is_empty()) {
            return format!("Gate error: {err}");
        }
        format!("Gate: {}", self.human_action())
    }

    /// Expanded explanation for the "How this was answered" section. Scores
    /// are percentages with their configured thresholds, not wire fields.
    pub fn human_detail_lines(&self) -> Vec<String> {
        if let Some(reason) = self.skipped.as_deref().filter(|s| !s.trim().is_empty()) {
            return vec![format!("Gate skipped — {}", human_phrase(reason))];
        }
        let mut out = Vec::new();
        out.push(format!("Gate: {}", self.human_action()));
        if let Some(ms) = self.latency_ms {
            out.push(format!("Gate took {}", fmt_duration(ms)));
        }
        match (self.needs_escalation, self.escalate_threshold) {
            (Some(v), Some(t)) => out.push(format!(
                "Escalation chance: {:.0}% (threshold {:.0}%)",
                v * 100.0,
                t * 100.0
            )),
            (Some(v), None) => out.push(format!("Escalation chance: {:.0}%", v * 100.0)),
            _ => {}
        }
        match (self.full_prob, self.full_tools_promote_prob) {
            (Some(p), Some(t)) => out.push(format!(
                "Full-tools chance: {:.0}% (switches at {:.0}%)",
                p * 100.0,
                t * 100.0
            )),
            (Some(p), None) => out.push(format!("Full-tools chance: {:.0}%", p * 100.0)),
            _ => {}
        }
        if let Some(tier) = self.tool_tier.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("Tool level: {}", human_phrase(tier)));
        }
        if let Some(e) = self.initial_effort.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("Starting effort: {e}"));
        }
        if let Some(err) = self.error.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("Gate error: {err}"));
        }
        out
    }

    /// Structured log fields (same data as the UI chip/detail).
    pub fn log_fields(&self) -> String {
        if let Some(reason) = self.skipped.as_deref().filter(|s| !s.trim().is_empty()) {
            return format!("gate=skipped gate_skip={reason}");
        }
        format!(
            "gate={action} gate_model={model} gate_ms={ms} esc={esc} esc_thr={esc_thr} tier={tier} full_prob={full} full_thr={full_thr} effort={effort} err={err}",
            action = if self.action.is_empty() { "-" } else { self.action.as_str() },
            model = if self.model.trim().is_empty() { "-" } else { self.model.trim() },
            ms = self.latency_ms.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
            esc = fmt_prob(self.needs_escalation).unwrap_or_else(|| "-".into()),
            esc_thr = fmt_prob(self.escalate_threshold).unwrap_or_else(|| "-".into()),
            tier = self.tool_tier.as_deref().unwrap_or("-"),
            full = fmt_prob(self.full_prob).unwrap_or_else(|| "-".into()),
            full_thr = fmt_prob(self.full_tools_promote_prob).unwrap_or_else(|| "-".into()),
            effort = self.initial_effort.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("-"),
            err = self.error.as_deref().map(log_token).unwrap_or_else(|| "none".into()),
        )
    }
}

/// One routing hop entry is stored as a short pre-rendered string, e.g.
/// `primary(basic) → request_more_tools → primary(full)`.
pub type Hop = String;

/// Compact trace for one assistant turn.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingTrace {
    /// `primary` or `escalation`.
    pub role: String,
    /// Configured display label for the answering backend.
    pub label: String,
    /// Configured model id for the answering backend.
    pub model: String,
    /// Model id the backend reported in its response/SSE `model` field.
    pub response_model: Option<String>,
    /// Reasoning effort sent (when any).
    pub effort: Option<String>,
    /// Primary thinking toggle actually serialized into the request, e.g.
    /// `think=false`; `None` when the field is not sent.
    pub think: Option<String>,
    /// When primary answered for escalation (fallback/offline), the log-safe
    /// reason token.
    pub fallback_reason: Option<String>,
    pub hops: Vec<Hop>,
    /// Tools attached on the final call.
    pub tools_tier: Option<String>,
    pub tools_count: usize,
    pub tool_names: Vec<String>,
    pub gate: Option<GateTrace>,
    /// Ordered timeline entries (gate check, hops, responder, TTFT, tools).
    pub events: Vec<String>,
    pub ttft_ms: Option<u64>,
    pub total_ms: Option<u64>,
    /// Tool calls executed during the turn (names, in order).
    pub tool_calls: Vec<String>,
}

fn log_token(s: &str) -> String {
    // Whitespace runs become one `_`; other unsafe characters become `_`;
    // repeated `_` collapse so `primary -> escalation` reads
    // `primary_->_escalation` instead of `primary___escalation`.
    let mapped: String = s
        .chars()
        .map(|c| {
            if c.is_whitespace() {
                '_'
            } else if c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '.' | ':' | '/' | '=' | '(' | ')' | '>' | ',')
            {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut clean = String::with_capacity(mapped.len());
    let mut last_underscore = false;
    for c in mapped.chars() {
        if c == '_' {
            if !last_underscore {
                clean.push('_');
            }
            last_underscore = true;
        } else {
            clean.push(c);
            last_underscore = false;
        }
    }
    let clean = clean.trim_matches('_').to_string();
    if clean.is_empty() { "-".into() } else { clean.chars().take(120).collect() }
}

/// Display-safe one-token field.
pub fn safe_token(s: &str) -> String {
    log_token(s)
}

impl RoutingTrace {
    pub fn new(role: &str, label: &str, model: &str) -> Self {
        Self {
            role: role.to_string(),
            label: label.to_string(),
            model: model.to_string(),
            ..Self::default()
        }
    }

    pub fn push_event(&mut self, event: impl Into<String>) {
        if self.events.len() < 64 {
            self.events.push(event.into());
        }
    }

    pub fn push_hop(&mut self, hop: impl Into<String>) {
        let hop = hop.into();
        self.hops.push(hop.clone());
        self.push_event(format!("hop: {hop}"));
    }

    pub fn record_tools(&mut self, tier: Option<&str>, names: &[String]) {
        self.tools_tier = tier.map(|t| t.to_string());
        self.tools_count = names.len();
        self.tool_names = names.to_vec();
        self.push_event(format!(
            "tools: {} ({})",
            tier.unwrap_or("-"),
            names.len()
        ));
    }

    pub fn record_gate(&mut self, gate: GateTrace) {
        let line = gate_summary(&gate);
        self.push_event(line);
        self.gate = Some(gate);
    }

    pub fn record_tool_call(&mut self, name: &str) {
        if self.tool_calls.len() < 128 {
            self.tool_calls.push(name.to_string());
            self.push_event(format!("tool: {name}"));
        }
    }

    /// True when the backend answered with a different model id than configured.
    pub fn model_mismatch(&self) -> Option<(&str, &str)> {
        let configured = self.model.trim();
        let served = self.response_model.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
        if !configured.is_empty() && served != configured {
            Some((configured, served))
        } else {
            None
        }
    }

    /// One-line badge shown on the message and in the live streaming row.
    pub fn badge(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let role = if self.role.trim().is_empty() { "-" } else { self.role.trim() };
        if !self.label.trim().is_empty() && self.label.trim() != role {
            parts.push(format!("{role} · {}", self.label.trim()));
        } else {
            parts.push(role.to_string());
        }
        match self.model_mismatch() {
            Some((configured, served)) => {
                parts.push(format!("model ≠ configured ({served}; config {configured})"));
            }
            None => {
                let m = self.response_model.as_deref().or(Some(self.model.as_str())).unwrap_or("");
                if !m.trim().is_empty() {
                    parts.push(m.trim().to_string());
                }
            }
        }
        if let Some(e) = self.effort.as_deref().filter(|s| !s.trim().is_empty()) {
            parts.push(format!("effort {e}"));
        }
        if let Some(t) = self.think.as_deref().filter(|s| !s.trim().is_empty()) {
            let t = t.trim();
            // Stored as the serialized field text (`think=false`,
            // `effort=high`); show it once without a doubled key.
            parts.push(if t.contains('=') { t.to_string() } else { format!("think {t}") });
        }
        if let Some(r) = self.fallback_reason.as_deref().filter(|s| !s.trim().is_empty()) {
            parts.push(format!("fallback reason={r}"));
        }
        if let Some(tier) = self.tools_tier.as_deref() {
            parts.push(format!("tools: {tier} ({})", self.tools_count));
        }
        if !self.hops.is_empty() {
            parts.push(format!("hops: {}", self.hops.join(" | ")));
        }
        parts.join(" · ")
    }

    /// Expanded timeline lines for the "Routing trace" section.
    pub fn timeline_lines(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        out.push(format!(
            "role={} label={} model={} response_model={} match={}",
            dash(&self.role),
            dash(&self.label),
            dash(&self.model),
            dash(self.response_model.as_deref().unwrap_or("")),
            if self.model_mismatch().is_some() { "DIFFERS" } else { "ok" },
        ));
        if let Some(e) = self.effort.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("effort: {e}"));
        }
        if let Some(t) = self.think.as_deref().filter(|s| !s.trim().is_empty()) {
            let t = t.trim();
            out.push(if t.contains('=') { t.to_string() } else { format!("think: {t}") });
        }
        if let Some(r) = self.fallback_reason.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("fallback: reason={r}"));
        }
        out.extend(self.events.iter().cloned());
        if let Some(ms) = self.ttft_ms {
            out.push(format!("ttft: {ms} ms"));
        }
        if let Some(ms) = self.total_ms {
            out.push(format!("total: {ms} ms"));
        }
        if !self.tool_calls.is_empty() {
            out.push(format!("tool calls: {}", self.tool_calls.join(", ")));
        }
        if !self.tool_names.is_empty() {
            out.push(format!("tools sent ({}): {}", self.tool_names.len(), self.tool_names.join(", ")));
        }
        out
    }

    /// Short, plain-language line shown on each assistant answer.
    pub fn human_summary(&self) -> String {
        let role = self.role.trim();
        let label = self.label.trim();
        let fallback = self.fallback_reason.as_deref().filter(|s| !s.trim().is_empty());
        let who = match role {
            "escalation" => {
                let base = if label.is_empty() || label.eq_ignore_ascii_case("escalation") {
                    "Escalated".to_string()
                } else {
                    format!("Escalated to {label}")
                };
                match fallback {
                    Some(r) => format!("{base} (fallback: {})", human_phrase(r)),
                    None => base,
                }
            }
            "primary" => {
                let base = if label.is_empty() || label.eq_ignore_ascii_case("primary") {
                    "Local".to_string()
                } else {
                    format!("Local · {label}")
                };
                match fallback {
                    Some(r) if label.is_empty() || label.eq_ignore_ascii_case("primary") => {
                        format!("Local fallback ({})", human_phrase(r))
                    }
                    Some(r) => format!("Local fallback · {label} ({})", human_phrase(r)),
                    None => base,
                }
            }
            _ if !label.is_empty() => label.to_string(),
            _ if !role.is_empty() => human_phrase(role),
            _ => "Answered".to_string(),
        };
        let mut parts = vec![who];
        if let Some((configured, served)) = self.model_mismatch() {
            parts.push(format!("served {served} (configured {configured})"));
        }
        if let Some(e) = self.effort.as_deref().filter(|s| !s.trim().is_empty()) {
            parts.push(format!("{} effort", e.trim()));
        }
        if let Some(t) = self.think.as_deref().filter(|s| !s.trim().is_empty()) {
            let t = t.trim();
            if let Some(v) = t.strip_prefix("think=") {
                parts.push(match v {
                    "false" => "thinking off".to_string(),
                    "true" => "thinking on".to_string(),
                    other => format!("thinking {other}"),
                });
            } else if !t.starts_with("effort=") {
                parts.push(format!("thinking {t}"));
            }
        }
        if self.tools_count > 0 {
            parts.push(format!("{} tools", self.tools_count));
        }
        if let Some(ms) = self.total_ms.or(self.ttft_ms) {
            parts.push(fmt_duration(ms));
        }
        parts.join(" · ")
    }

    /// Expanded explanation for the "How this was answered" section. This is
    /// deliberately friendlier than `timeline_lines()` and `detail_lines()`,
    /// which remain raw diagnostics for logs and tooling.
    pub fn human_detail_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        let role = self.role.trim();
        let label = self.label.trim();
        let source = match role {
            "escalation" => {
                if label.is_empty() || label.eq_ignore_ascii_case("escalation") {
                    "Escalation backend".to_string()
                } else {
                    format!("Escalated to {label}")
                }
            }
            "primary" => {
                if label.is_empty() || label.eq_ignore_ascii_case("primary") {
                    "Local backend".to_string()
                } else {
                    format!("Local backend: {label}")
                }
            }
            _ if !label.is_empty() => label.to_string(),
            _ => "Backend".to_string(),
        };
        out.push(format!("Answered by: {source}"));
        if let Some((configured, served)) = self.model_mismatch() {
            out.push(format!("Model mismatch: backend served {served}, configured {configured}"));
        } else if let Some(m) = self.response_model.as_deref().filter(|s| !s.trim().is_empty()).or(Some(self.model.as_str())).filter(|s| !s.trim().is_empty()) {
            out.push(format!("Model: {}", m.trim()));
        }
        if let Some(e) = self.effort.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("Reasoning effort: {}", e.trim()));
        }
        if let Some(t) = self.think.as_deref().filter(|s| !s.trim().is_empty()) {
            let t = t.trim();
            let explained = if let Some(v) = t.strip_prefix("think=") {
                match v {
                    "false" => "off".to_string(),
                    "true" => "on".to_string(),
                    other => other.to_string(),
                }
            } else if t.starts_with("effort=") {
                format!("effort {}", t.trim_start_matches("effort="))
            } else {
                t.to_string()
            };
            out.push(format!("Thinking: {explained}"));
        }
        if let Some(r) = self.fallback_reason.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("Fallback reason: {}", human_phrase(r)));
        }
        if !self.tool_names.is_empty() {
            out.push(format!(
                "Tools offered ({}): {}",
                self.tool_names.len(),
                self.tool_names.join(", ")
            ));
        } else if self.tools_count > 0 {
            out.push(format!("Tools offered: {}", self.tools_count));
        } else if let Some(tier) = self.tools_tier.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push(format!("Tool level: {}", human_phrase(tier)));
        }
        if !self.hops.is_empty() {
            out.push("Route changes:".to_string());
            for hop in &self.hops {
                out.push(format!("  {}", humanize_hop(hop)));
            }
        }
        if let Some(g) = &self.gate {
            out.extend(g.human_detail_lines());
        }
        if let Some(ms) = self.ttft_ms {
            out.push(format!("First token: {}", fmt_duration(ms)));
        }
        if let Some(ms) = self.total_ms {
            out.push(format!("Total time: {}", fmt_duration(ms)));
        }
        if !self.tool_calls.is_empty() {
            out.push(format!("Tools used: {}", self.tool_calls.join(", ")));
        }
        out
    }

    /// Structured log line for `saccade.log` (no prompts, no secrets).
    pub fn log_line(&self) -> String {
        let mismatch = self.model_mismatch().map(|_| "differs").unwrap_or("ok");
        format!(
            "routing trace: role={role} label={label} model={model} response_model={resp} model_match={mismatch} effort={effort} think={think} fallback_reason={fb} hops={hops} tools={tools} tier={tier} tool_names={names} ttft_ms={ttft} total_ms={total} tool_calls={calls} {gate}",
            role = if self.role.trim().is_empty() { "-" } else { self.role.trim() },
            label = if self.label.trim().is_empty() { "-".to_string() } else { log_token(&self.label) },
            model = if self.model.trim().is_empty() { "-".to_string() } else { log_token(&self.model) },
            resp = self.response_model.as_deref().map(log_token).unwrap_or_else(|| "-".into()),
            mismatch = mismatch,
            effort = self.effort.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("-"),
            think = self.think.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("-"),
            fb = self.fallback_reason.as_deref().map(log_token).unwrap_or_else(|| "none".into()),
            hops = if self.hops.is_empty() { "-".to_string() } else { self.hops.iter().map(|h| log_token(h)).collect::<Vec<_>>().join(";") },
            tools = self.tools_count,
            tier = self.tools_tier.as_deref().unwrap_or("-"),
            names = if self.tool_names.is_empty() { "-".to_string() } else { self.tool_names.join(",") },
            ttft = self.ttft_ms.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
            total = self.total_ms.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
            calls = if self.tool_calls.is_empty() { "-".to_string() } else { self.tool_calls.join(",") },
            gate = self.gate.as_ref().map(|g| g.log_fields()).unwrap_or_else(|| "gate=-".into()),
        )
    }
}

/// Compact outbound role/message/char counts, e.g.
/// `outbound: sys=1/2400ch user=2/120ch asst=1/80ch tool=1/900ch`.
pub fn outbound_summary(messages: &[ChatMessage]) -> String {
    outbound_summary_with_system("", messages)
}

/// Same as [`outbound_summary`], counting the separately-built system prompt
/// (primary requests pass it outside the trimmed conversation).
pub fn outbound_summary_with_system(system_prompt: &str, messages: &[ChatMessage]) -> String {
    let (mut n_sys, mut n_user, mut n_asst, mut n_tool) = (0usize, 0, 0, 0);
    let (mut c_sys, mut c_user, mut c_asst, mut c_tool) = (0usize, 0, 0, 0);
    if !system_prompt.trim().is_empty() {
        n_sys = 1;
        c_sys = system_prompt.chars().count();
    }
    for m in messages {
        let mut chars = m.content.chars().count();
        for c in &m.tool_calls {
            chars += c.function.name.chars().count() + c.function.arguments.chars().count();
        }
        let (n, c) = match m.role {
            Role::System => (&mut n_sys, &mut c_sys),
            Role::User => (&mut n_user, &mut c_user),
            Role::Assistant => (&mut n_asst, &mut c_asst),
            Role::Tool => (&mut n_tool, &mut c_tool),
        };
        *n += 1;
        *c += chars;
    }
    format!(
        "outbound: sys={n_sys}/{c_sys}ch user={n_user}/{c_user}ch asst={n_asst}/{c_asst}ch tool={n_tool}/{c_tool}ch ({} msgs)",
        messages.len() + if n_sys > 0 { 1 } else { 0 }
    )
}

/// Same summary for serialized OpenAI-style API messages (escalation payload).
pub fn outbound_summary_json(api: &[Value]) -> String {
    let (mut n_sys, mut n_user, mut n_asst, mut n_tool) = (0usize, 0, 0, 0);
    let (mut c_sys, mut c_user, mut c_asst, mut c_tool) = (0usize, 0, 0, 0);
    for m in api {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let mut chars = m
            .get("content")
            .map(|c| match c {
                Value::String(s) => s.chars().count(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .map(|t| t.chars().count())
                    .sum(),
                _ => 0,
            })
            .unwrap_or(0);
        if let Some(tcs) = m.get("tool_calls").and_then(|t| t.as_array()) {
            for tc in tcs {
                chars += tc
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .map(|v| v.len())
                    .unwrap_or(0)
                    + tc
                        .pointer("/function/arguments")
                        .and_then(|v| v.as_str())
                        .map(|v| v.chars().count())
                        .unwrap_or(0);
            }
        }
        let (n, c) = match role {
            "system" | "developer" => (&mut n_sys, &mut c_sys),
            "user" => (&mut n_user, &mut c_user),
            "assistant" => (&mut n_asst, &mut c_asst),
            "tool" => (&mut n_tool, &mut c_tool),
            _ => continue,
        };
        *n += 1;
        *c += chars;
    }
    format!(
        "outbound: sys={n_sys}/{c_sys}ch user={n_user}/{c_user}ch asst={n_asst}/{c_asst}ch tool={n_tool}/{c_tool}ch ({} msgs)",
        api.len()
    )
}

/// Build the gate trace for one evaluated decision report from live config.
pub fn gate_from_report(
    cfg: &crate::config::DecisionConfig,
    esc: &crate::config::EscalationConfig,
    report: &crate::decision::GateReport,
) -> GateTrace {
    let mut action = report.action.as_str().to_string();
    if let Some(err) = report.error.as_deref().filter(|s| !s.trim().is_empty()) {
        action = format!("err={}", safe_token(err));
    }
    GateTrace {
        skipped: None,
        model: if report.model.trim().is_empty() {
            cfg.model.trim().to_string()
        } else {
            report.model.clone()
        },
        latency_ms: Some(report.latency_ms.max(0.0).round() as u64),
        needs_escalation: report.result.needs_escalation,
        escalate_threshold: Some(cfg.escalate_threshold),
        tool_tier: report.result.tool_tier.map(|t| t.as_str().to_string()),
        full_prob: report.result.tool_tier_full_prob,
        full_tools_promote_prob: Some(cfg.full_tools_promote_prob),
        initial_effort: report.result.initial_effort.clone(),
        effort_levels: esc
            .reasoning_effort_levels
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        action,
        error: report.error.as_deref().map(safe_token),
    }
}

/// Gate trace for a turn where the gate did not run.
pub fn gate_skipped(reason: &str, model: &str) -> GateTrace {
    GateTrace {
        skipped: Some(safe_token(reason)),
        model: model.trim().to_string(),
        ..GateTrace::default()
    }
}

fn dash(s: &str) -> &str {
    let t = s.trim();
    if t.is_empty() { "-" } else { t }
}

/// Extract tool names from a rendered tools JSON array.
pub fn tool_names_from_specs(specs: &[serde_json::Value]) -> Vec<String> {
    specs
        .iter()
        .filter_map(|v| v.pointer("/function/name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn badge_flags_model_mismatch_and_fallback_reason() {
        let mut t = RoutingTrace::new("primary", "front", "configured-model");
        t.response_model = Some("served-model".into());
        t.fallback_reason = Some("connect_refused".into());
        t.effort = Some("high".into());
        let b = t.badge();
        assert!(b.contains("primary · front"), "{b}");
        assert!(b.contains("model ≠ configured (served-model; config configured-model)"), "{b}");
        assert!(b.contains("effort high"), "{b}");
        assert!(b.contains("fallback reason=connect_refused"), "{b}");
        assert!(t.model_mismatch().is_some());

        t.response_model = Some("configured-model".into());
        assert!(t.model_mismatch().is_none());
        assert!(t.badge().contains("configured-model"));
        assert!(!t.badge().contains("≠"));
    }

    #[test]
    fn gate_summary_and_details_cover_evaluated_and_skipped() {
        let g = GateTrace {
            model: "gate-m".into(),
            latency_ms: Some(61),
            needs_escalation: Some(0.77),
            escalate_threshold: Some(0.4),
            tool_tier: Some("full".into()),
            full_prob: Some(0.8),
            full_tools_promote_prob: Some(0.3),
            initial_effort: Some("high".into()),
            effort_levels: vec!["low".into(), "medium".into(), "high".into()],
            action: "escalate".into(),
            error: None,
            skipped: None,
        };
        assert_eq!(gate_summary(&g), "gate: esc 0.77 · full 0.80 · high · 61 ms");
        let d = g.detail_lines().join("\n");
        assert!(d.contains("needs_escalation = 0.770 (threshold 0.400) -> at/over"), "{d}");
        assert!(d.contains("full_prob 0.800, promote at 0.300"), "{d}");
        assert!(d.contains("initial_effort = high (allowed: low,medium,high; ok)"), "{d}");
        assert!(d.contains("action: escalate"), "{d}");
        assert!(g.log_fields().contains("gate=escalate"));
        assert!(g.log_fields().contains("esc=0.77 esc_thr=0.40"));
        assert!(g.log_fields().contains("full_prob=0.80 full_thr=0.30"));

        let s = GateTrace { skipped: Some("sticky_escalation".into()), ..Default::default() };
        assert_eq!(gate_summary(&s), "gate: skipped (sticky_escalation)");
        assert_eq!(s.log_fields(), "gate=skipped gate_skip=sticky_escalation");
        assert_eq!(s.detail_lines(), vec!["skipped: sticky_escalation".to_string()]);
    }

    #[test]
    fn trace_timeline_log_line_and_tools() {
        let mut t = RoutingTrace::new("escalation", "label-x", "cfg-model");
        t.record_gate(GateTrace { action: "escalate".into(), latency_ms: Some(12), needs_escalation: Some(0.9), escalate_threshold: Some(0.4), ..Default::default() });
        t.push_hop("primary(basic) -> escalate_reasoning -> escalation");
        t.record_tools(Some("full"), &["a".into(), "b".into()]);
        t.record_tool_call("a");
        t.response_model = Some("cfg-model".into());
        t.ttft_ms = Some(140);
        t.total_ms = Some(900);
        let b = t.badge();
        assert!(b.contains("escalation · label-x"), "{b}");
        assert!(b.contains("tools: full (2)"), "{b}");
        assert!(b.contains("primary(basic) -> escalate_reasoning -> escalation"), "{b}");
        let tl = t.timeline_lines().join("\n");
        assert!(tl.contains("role=escalation"), "{tl}");
        assert!(tl.contains("ttft: 140 ms"), "{tl}");
        assert!(tl.contains("tools sent (2): a, b"), "{tl}");
        let log = t.log_line();
        assert!(log.contains("role=escalation"), "{log}");
        assert!(log.contains("response_model=cfg-model"), "{log}");
        assert!(log.contains("model_match=ok"), "{log}");
        assert!(log.contains("tool_names=a,b"), "{log}");
        assert!(log.contains("gate=escalate"), "{log}");
        // Log tokens keep the ASCII arrow and do not mangle spaces into `___`.
        assert!(log.contains("primary(basic)_->_escalate_reasoning_->_escalation"), "{log}");
    }

    #[test]
    fn human_ui_text_is_plain_language_and_hides_wire_fields() {
        let mut t = RoutingTrace::new("escalation", "Glimmer 1.5", "glimmer-model");
        t.response_model = Some("glimmer-model".into());
        t.effort = Some("high".into());
        t.record_tools(Some("full"), &["screenshot".into(), "web_search".into()]);
        t.record_gate(GateTrace {
            model: "gate-m".into(),
            latency_ms: Some(61),
            needs_escalation: Some(0.77),
            escalate_threshold: Some(0.4),
            tool_tier: Some("full".into()),
            full_prob: Some(0.8),
            full_tools_promote_prob: Some(0.3),
            initial_effort: Some("high".into()),
            action: "escalate".into(),
            ..Default::default()
        });
        t.push_hop("escalation -> primary (fallback reason=connect_refused)");
        t.push_hop("primary(basic) -> primary(full) (reason=request_more_tools:need more tools)");
        t.ttft_ms = Some(250);
        t.total_ms = Some(1400);
        t.record_tool_call("web_search");

        let line = t.human_summary();
        assert!(line.starts_with("Escalated to Glimmer 1.5"), "{line}");
        assert!(line.contains("high effort"), "{line}");
        assert!(line.contains("2 tools"), "{line}");
        assert!(line.contains("1.4 s"), "{line}");
        assert!(!line.contains("role="), "{line}");
        assert!(!line.starts_with("gate:"), "{line}");

        let details = t.human_detail_lines().join("\n");
        assert!(details.contains("Answered by: Escalated to Glimmer 1.5"), "{details}");
        assert!(details.contains("Gate: routed to escalation"), "{details}");
        assert!(details.contains("Escalation chance: 77% (threshold 40%)"), "{details}");
        assert!(details.contains("Full-tools chance: 80% (switches at 30%)"), "{details}");
        assert!(details.contains("Tools offered (2): screenshot, web_search"), "{details}");
        assert!(details.contains("escalated → local"), "{details}");
        assert!(details.contains("local(basic) → local(full)"), "{details}");
        assert!(details.contains("more tools requested"), "{details}");
        assert!(details.contains("connection refused"), "{details}");
        assert!(details.contains("First token: 250 ms"), "{details}");
        assert!(details.contains("Total time: 1.4 s"), "{details}");
        assert!(!details.contains("needs_escalation ="), "{details}");
        assert!(!details.contains("outbound:"), "{details}");

        let g = GateTrace { skipped: Some("sticky_escalation".into()), ..Default::default() };
        assert_eq!(g.human_summary(), "Gate skipped — chat pinned to escalation");
        assert_eq!(g.human_detail_lines(), vec!["Gate skipped — chat pinned to escalation".to_string()]);
    }

    #[test]
    #[test]
    fn outbound_summaries_count_roles_and_chars() {
        let msgs = vec![
            ChatMessage::user("hello"),
            ChatMessage::assistant("hi there"),
            ChatMessage::tool("id1", "0123456789"),
        ];
        let s = outbound_summary(&msgs);
        assert_eq!(s, "outbound: sys=0/0ch user=1/5ch asst=1/8ch tool=1/10ch (3 msgs)");
        let with_sys = outbound_summary_with_system("abc", &msgs);
        assert_eq!(with_sys, "outbound: sys=1/3ch user=1/5ch asst=1/8ch tool=1/10ch (4 msgs)");
        let api = vec![
            serde_json::json!({"role":"system","content":"abc"}),
            serde_json::json!({"role":"user","content":"hello"}),
        ];
        assert_eq!(outbound_summary_json(&api), "outbound: sys=1/3ch user=1/5ch asst=0/0ch tool=0/0ch (2 msgs)");
    }

    #[test]
    fn think_toggle_is_shown_once_in_badge_and_timeline() {
        let mut t = RoutingTrace::new("primary", "p", "m");
        t.think = Some("think=false".into());
        let b = t.badge();
        assert!(b.contains("think=false"), "{b}");
        assert!(!b.contains("think think=false"), "{b}");
        let tl = t.timeline_lines().join("\n");
        assert!(tl.contains("think=false"), "{tl}");
        assert!(!tl.contains("think: think=false"), "{tl}");
        // A plain value without `=` keeps the readable label.
        t.think = Some("off".into());
        assert!(t.badge().contains("think off"), "{}", t.badge());
    }

    #[test]
    fn gate_from_report_maps_thresholds_and_errors() {
        use crate::config::{DecisionConfig, EscalationConfig};
        use crate::decision::{DecisionResult, GateAction, GateReport, ProbeStatus, ToolTier};
        let cfg = DecisionConfig { escalate_threshold: 0.4, full_tools_promote_prob: 0.3, model: "cfg".into(), ..DecisionConfig::default() };
        let esc = EscalationConfig { reasoning_effort_levels: vec!["low".into(), "high".into()], ..EscalationConfig::default() };
        let report = GateReport {
            action: GateAction::Escalate,
            result: DecisionResult { needs_escalation: Some(0.77), tool_tier: Some(ToolTier::Full), tool_tier_full_prob: Some(0.8), initial_effort: Some("high".into()) },
            model: "gate-m".into(),
            latency_ms: 60.6,
            images: 0,
            error: None,
            timed_out: false,
            connection_failed: false,
            probe: ProbeStatus::Ready,
            raw_state: None,
            raw_questions: None,
            raw_response: None,
        };
        let g = gate_from_report(&cfg, &esc, &report);
        assert_eq!(gate_summary(&g), "gate: esc 0.77 · full 0.80 · high · 61 ms");
        assert_eq!(g.action, "escalate");
        assert_eq!(g.escalate_threshold, Some(0.4));
        assert_eq!(g.effort_levels, vec!["low".to_string(), "high".to_string()]);

        let err_report = GateReport { error: Some("gate timed out".into()), ..report };
        let ge = gate_from_report(&cfg, &esc, &err_report);
        assert!(ge.action.starts_with("err="), "{}", ge.action);
        assert_eq!(ge.log_fields().contains("err=gate_timed_out"), true);
        let s = gate_skipped("sticky_escalation", "m");
        assert_eq!(gate_summary(&s), "gate: skipped (sticky_escalation)");
    }

    #[test]
    fn tool_name_extraction_reads_function_names_only() {
        let specs = vec![json!({"type":"function","function":{"name":"alpha"}}), json!({"type":"function","function":{"name":"beta"}})];
        assert_eq!(tool_names_from_specs(&specs), vec!["alpha".to_string(), "beta".to_string()]);
    }

    #[test]
    fn trace_serde_roundtrip_and_defaults() {
        let mut t = RoutingTrace::new("primary", "p", "m");
        t.record_tools(Some("full"), &["a".into()]);
        let text = serde_json::to_string(&t).unwrap();
        let back: RoutingTrace = serde_json::from_str(&text).unwrap();
        assert_eq!(back, t);
        // Old history entries without a trace still deserialize.
        assert!(serde_json::from_str::<RoutingTrace>("{}").is_ok());
    }

    #[test]
    fn recording_is_cheap_enough_for_the_hot_path() {
        let start = std::time::Instant::now();
        let mut t = RoutingTrace::new("escalation", "label", "model");
        for i in 0..200 {
            t.push_event(format!("event {i}"));
            t.record_tool_call("tool");
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        // Far below the 5 ms primary / 8 ms escalation harness ceilings; this
        // only guards against accidental heavy work (serialization, IO) here.
        assert!(elapsed_ms < 5.0, "trace recording took {elapsed_ms} ms");
    }
}
