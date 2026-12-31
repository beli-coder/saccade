//! Model escalation: hand hard turns to the configured secondary chat backend
//! (the `escalation` role) while ordinary chat stays on the primary backend.
//!
//! This module is portable (no UI): tool schema, request translation, SSE
//! parsing with inline `<think>` fallback, the remote streaming client, session
//! state helpers, fallback policy and the structured log lines. The app only
//! wires UI state to these functions.

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::chat::{
    ChatMessage, EscalationState, Role, ToolCall, VisionModel, estimate_messages_tokens,
    messages_to_api, trim_to_budget,
};
use crate::config::EscalationConfig;
use crate::provider::{ProviderEvent, StreamState};
use crate::sse::SseDecoder;

pub const ESCALATE_TOOL_NAME: &str = "escalate_reasoning";

/// Reasons the front-end model may pass to `escalate_reasoning`.
pub const REASONS: [&str; 5] = [
    "multi_step_math",
    "statics_physics",
    "complex_code",
    "hard_reasoning",
    "unsure",
];

/// Minimal front-end tool schema. It deliberately has no `summary`,
/// `rewritten_prompt` or `reasoning_effort` parameters: the small model can
/// drop signs, angles or constraints when paraphrasing.
pub fn tool_spec() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": ESCALATE_TOOL_NAME,
            "description": "Escalate multi-step STEM, statics, proofs, complex code/debugging, or hard problems to a stronger model.",
            "parameters": {
                "type": "object",
                "properties": {
                    "reason": {
                        "type": "string",
                        "enum": ["multi_step_math", "statics_physics", "complex_code", "hard_reasoning", "unsure"]
                    }
                },
                "required": ["reason"]
            }
        }
    })
}

/// Parse the `reason` argument; unknown or garbled values become `unsure`.
pub fn parse_reason(arguments: &str) -> String {
    let raw = serde_json::from_str::<Value>(arguments)
        .ok()
        .and_then(|v| v.get("reason").and_then(|r| r.as_str()).map(|s| s.trim().to_string()))
        .unwrap_or_default();
    if REASONS.contains(&raw.as_str()) {
        raw
    } else {
        "unsure".into()
    }
}

/// Control tool exposed on escalated turns (when the backend config enables
/// `supports_return_to_primary_tool`): hand this turn back to the primary
/// backend and clear the sticky escalation state.
pub const RETURN_TO_PRIMARY_TOOL: &str = "return_to_primary";

pub fn return_to_primary_spec() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": RETURN_TO_PRIMARY_TOOL,
            "description": "Send this turn back to the primary backend when it is a better fit (local tools, files, screen, or a simpler request). Clears the escalated session for this chat.",
            "parameters": {
                "type": "object",
                "properties": {
                    "reason": {"type": "string"}
                }
            }
        }
    })
}

/// Parse the `reason` argument for return_to_primary (free text, log-safe).
pub fn parse_return_reason(arguments: &str) -> String {
    let raw = serde_json::from_str::<Value>(arguments)
        .ok()
        .and_then(|v| v.get("reason").and_then(|r| r.as_str()).map(|s| s.trim().to_string()))
        .unwrap_or_default();
    let clean: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' ') { c } else { '_' })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join("_");
    if clean.is_empty() { "unspecified".into() } else { clean.chars().take(60).collect() }
}

/// Result of checking escalated turns for `return_to_primary`.
#[derive(Debug, Clone, PartialEq)]
pub enum ReturnIntercept {
    Return(String),
    None,
    Ignored,
}

/// Remove a `return_to_primary` call from `tool_calls` (no synthetic tool
/// result is sent back) and report whether to route the turn to primary.
pub fn intercept_return_call(
    tool_calls: &mut Vec<ToolCall>,
    on_escalated_turn: bool,
    enabled: bool,
) -> ReturnIntercept {
    let mut found: Option<String> = None;
    tool_calls.retain(|call| {
        if call.function.name == RETURN_TO_PRIMARY_TOOL {
            if found.is_none() {
                found = Some(parse_return_reason(&call.function.arguments));
            }
            false
        } else {
            true
        }
    });
    match found {
        None => ReturnIntercept::None,
        Some(reason) if on_escalated_turn && enabled => ReturnIntercept::Return(reason),
        Some(_) => ReturnIntercept::Ignored,
    }
}

/// Routing meta-tools are role-specific protocol controls; they are never
/// offered to or replayed into a backend as ordinary tools.
pub fn is_routing_meta_tool(name: &str) -> bool {
    name == crate::tool_tiers::REQUEST_MORE_TOOLS_TOOL
        || name == ESCALATE_TOOL_NAME
        || name == RETURN_TO_PRIMARY_TOOL
}

/// Tool specs sent to the escalated model: every real (non-routing) tool from
/// `available` in order, plus `return_to_primary` only when enabled.
///
/// With `forward_tools` empty (the default) all real tools are forwarded, so
/// escalation gets exact parity with the primary `full` tier. A non-empty list
/// (or `*`) still never lets a routing meta-tool through.
pub fn forwarded_tools(available: &[Value], cfg: &EscalationConfig) -> Vec<Value> {
    let allow_all = cfg.forward_tools.iter().all(|t| t.trim().is_empty())
        || cfg.forward_tools.iter().any(|t| t.trim() == "*");
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for spec in available {
        let Some(name) = spec.pointer("/function/name").and_then(|n| n.as_str()) else {
            continue;
        };
        if is_routing_meta_tool(name) {
            continue;
        }
        if !allow_all && !cfg.forward_tools.iter().any(|t| t.trim() == name) {
            continue;
        }
        if seen.iter().any(|s| s == name) {
            continue;
        }
        seen.push(name.to_string());
        out.push(spec.clone());
    }
    if cfg.supports_return_to_primary_tool {
        out.push(return_to_primary_spec());
    }
    out
}

/// Remove routing meta-tool calls from a copy of the history before it is sent
/// to the escalation backend: the escalated model is not offered
/// `request_more_tools`, `escalate_reasoning` or `return_to_primary` as history,
/// their matching tool results are dropped with them, and real tool calls,
/// tool results and prior assistant/user turns survive intact. Returns how
/// many calls were removed.
pub fn strip_routing_meta_history(messages: &mut Vec<ChatMessage>) -> usize {
    let mut removed = 0usize;
    let mut removed_ids: Vec<String> = Vec::new();
    for m in messages.iter_mut() {
        if m.tool_calls.iter().any(|c| is_routing_meta_tool(&c.function.name)) {
            let before = m.tool_calls.len();
            for c in m.tool_calls.iter().filter(|c| is_routing_meta_tool(&c.function.name)) {
                let id = c.id.trim();
                if !id.is_empty() {
                    removed_ids.push(id.to_string());
                }
            }
            m.tool_calls.retain(|c| !is_routing_meta_tool(&c.function.name));
            removed += before - m.tool_calls.len();
        }
    }
    if !removed_ids.is_empty() {
        // A tool result that answered a removed meta call is an orphan now;
        // chat templates reject those, so drop it with its call.
        messages.retain(|m| {
            !(m.role == Role::Tool
                && m.tool_call_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| removed_ids.iter().any(|r| r == id))
                    .is_some())
        });
    }
    if removed > 0 {
        // An assistant message whose only calls were meta-tools carries no
        // content once they are gone; it is not conversation content.
        messages.retain(|m| {
            !(m.role == Role::Assistant
                && m.tool_calls.is_empty()
                && m.content.trim().is_empty()
                && m.images.is_empty()
                && m.reasoning.as_deref().unwrap_or("").trim().is_empty()
                && m.tool_call_id.is_none())
        });
    }
    removed
}

/// Character count of a message payload's content (string or multimodal array).
fn content_chars(content: &Value) -> usize {
    match content {
        Value::String(t) => t.chars().count(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| p.get("text").and_then(|t| t.as_str()).map(|t| t.chars().count()).unwrap_or(0))
            .sum(),
        _ => 0,
    }
}

/// Compact structured `saccade.log` line describing exactly what the escalated
/// request carries: message count, ordered role:char-length summary, tool count
/// and exact tool names, configured model and reasoning effort. Never includes
/// prompts, secrets or headers.
pub fn log_outbound(cfg: &EscalationConfig, pl: &EscalationPayload) -> String {
    let msgs = pl.payload.get("messages").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    let role_parts: Vec<String> = msgs
        .iter()
        .map(|m| {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("?");
            let short = match role {
                "system" => "sys",
                "assistant" => "asst",
                "tool" => "tool",
                "user" => "user",
                other => other,
            };
            format!("{short}:{}", content_chars(&m["content"]))
        })
        .collect();
    let tool_names: Vec<String> = pl
        .payload
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.pointer("/function/name").and_then(|n| n.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    format!(
        "escalation outbound: msg_count={} roles={} tools={} tool_names={} model={} effort={} history_cap={}",
        msgs.len(),
        role_parts.join(","),
        tool_names.len(),
        if tool_names.is_empty() { "-".to_string() } else { tool_names.join(",") },
        if cfg.model.trim().is_empty() { "-" } else { cfg.model.trim() },
        if pl.reasoning_effort.trim().is_empty() { "-" } else { pl.reasoning_effort.trim() },
        cfg.history_cap,
    )
}

/// Remove front-end instructions about escalation from the escalated model's
/// system prompt. Drops any line that mentions `escalate_reasoning` or
/// delegating to another model.
pub fn clean_system_prompt(prompt: &str) -> String {
    let kept: Vec<&str> = prompt
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            !(lower.contains("escalate_reasoning")
                || lower.contains("escalate reasoning")
                || lower.contains("another model")
                || lower.contains("delegate to"))
        })
        .collect();
    kept.join("\n").trim().to_string()
}

/// `host:port` of a base URL for the `escalation target:` log line.
pub fn host_of(base_url: &str) -> String {
    let lower = base_url.trim();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .unwrap_or(lower);
    rest.split('/').next().unwrap_or("").to_string()
}

/// Bearer token from a named environment variable (unset/empty -> None).
pub fn resolve_env_api_key(name: Option<&str>) -> Option<String> {
    let name = name.map(str::trim).filter(|s| !s.is_empty())?;
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Bearer token for the escalation endpoint. Same precedence as Primary: the
/// configured environment variable wins when set; otherwise the DPAPI-stored
/// secret (`cfg.api_key`) is used. Neither is ever written to config.toml/logs.
pub fn resolve_api_key(cfg: &EscalationConfig) -> Option<String> {
    resolve_env_api_key(cfg.api_key_env.as_deref()).or_else(|| {
        cfg.api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
    })
}

/// Today's date as `YYYY-MM-DD`, captured once per session for the pinned
/// `chat_template_kwargs.current_date`.
pub fn today_date() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// Strip image parts from serialized API messages (when escalation vision is
/// disabled). Returns how many image parts were removed.
pub fn strip_images(api: &mut Vec<Value>) -> usize {
    let mut removed = 0;
    let mut out: Vec<Value> = Vec::with_capacity(api.len());
    for mut msg in api.drain(..) {
        if let Some(parts) = msg.get_mut("content").and_then(|c| c.as_array_mut()) {
            let before = parts.len();
            parts.retain(|p| p.get("type").and_then(|t| t.as_str()) != Some("image_url"));
            removed += before - parts.len();
            if parts.is_empty() {
                continue;
            }
            // A lone text part can go back to a plain string, as it was sent.
            if parts.len() == 1 {
                if let Some(text) = parts[0].get("text").and_then(|t| t.as_str()) {
                    let text = text.to_string();
                    msg["content"] = Value::String(text);
                }
            }
        }
        out.push(msg);
    }
    *api = out;
    removed
}

fn insert_template_kwarg(payload: &mut Value, key: &str, value: Value) {
    let obj = payload.as_object_mut().expect("payload object");
    let kwargs = obj
        .entry("chat_template_kwargs")
        .or_insert_with(|| json!({}));
    if !kwargs.is_object() {
        *kwargs = json!({});
    }
    kwargs[key] = value;
}

/// Result of translating one escalated request.
#[derive(Debug, Clone, PartialEq)]
pub struct EscalationPayload {
    pub payload: Value,
    pub images_stripped: usize,
    pub tools_sent: usize,
    pub messages_sent: usize,
    pub current_date: Option<String>,
    pub reasoning_effort: String,
    pub max_tokens: u32,
}

/// Build the `/v1/chat/completions` body for the escalated model.
///
/// `messages` is the raw conversation (the raw user text plus history). The
/// oldest whole turns are dropped until the prompt fits `cfg.history_cap`
/// tokens using Saccade's estimator (the current turn is always kept).
/// Historical `reasoning` text is never serialized (messages_to_api only sends
/// content and tool calls). Images are removed unless `supports_vision`.
pub fn build_payload(
    cfg: &EscalationConfig,
    reasoning_effort: &str,
    max_tokens: u32,
    current_date: Option<&str>,
    messages: &[ChatMessage],
    system_prompt: &str,
    available_tools: Option<&[Value]>,
    vision: VisionModel,
) -> EscalationPayload {
    let mut msgs: Vec<ChatMessage> = messages.to_vec();
    // An empty trailing assistant placeholder (the streaming slot) is not
    // conversation content.
    while matches!(
        msgs.last(),
        Some(m) if m.role == Role::Assistant
            && m.content.trim().is_empty()
            && m.tool_calls.is_empty()
            && m.images.is_empty()
            && m.reasoning.as_deref().unwrap_or("").trim().is_empty()
            && m.tool_call_id.is_none()
    ) {
        msgs.pop();
    }
    // Historical reasoning is never serialized; clear it from the working copy
    // so a long prior reasoning block cannot inflate the token estimate and
    // cause real turns to be trimmed away under an explicit cap.
    for m in msgs.iter_mut() {
        m.reasoning = None;
    }
    // Routing meta-tools exist only on the primary front end; never replay
    // their calls into the escalation history. Real tool calls/results and
    // prior turns stay untouched.
    strip_routing_meta_history(&mut msgs);
    // Full history by default (history_cap = 0): prior conversation and tool
    // results must reach the escalated model intact, including sticky
    // follow-ups. A positive cap is an explicit opt-in limit.
    if cfg.history_cap > 0 {
        let current_start = msgs.iter().rposition(|m| m.role == Role::User).unwrap_or(0);
        let current_tokens = estimate_messages_tokens(&msgs[current_start..], vision);
        let budget = cfg.history_cap.max(current_tokens);
        trim_to_budget(&mut msgs, budget, vision);
    }
    let mut api = messages_to_api("", &msgs);
    let clean_system = clean_system_prompt(system_prompt);
    if !clean_system.is_empty() {
        api.insert(0, json!({"role": "system", "content": clean_system}));
    }
    let images_stripped = if cfg.supports_images {
        0
    } else {
        strip_images(&mut api)
    };
    let messages_sent = api.len();

    let tools = available_tools
        .map(|t| forwarded_tools(t, cfg))
        .unwrap_or_default();
    let tools_sent = tools.len();

    // f32 -> clean JSON decimals (0.95, not 0.949999988079071).
    let round4 = |v: f32| ((v as f64) * 10_000.0).round() / 10_000.0;
    let mut payload = json!({
        "model": cfg.model,
        "messages": api,
        "stream": true,
        "stream_options": {"include_usage": true},
        "temperature": round4(cfg.temperature),
        "max_tokens": max_tokens,
        "top_p": round4(cfg.top_p),
    });
    if cfg.top_k > 0 {
        payload["top_k"] = json!(cfg.top_k);
    }
    let effort = reasoning_effort.trim();
    if !effort.is_empty() {
        if let Some(param) = cfg
            .reasoning_effort_param
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            if cfg.reasoning_effort_in_template_kwargs {
                insert_template_kwarg(&mut payload, param, json!(effort));
            } else {
                payload[param] = json!(effort);
            }
        }
    }
    let date = current_date.map(|d| d.trim()).filter(|d| !d.is_empty());
    if let Some(d) = date {
        insert_template_kwarg(&mut payload, "current_date", json!(d));
    }
    if !tools.is_empty() {
        payload["tools"] = Value::Array(tools);
        payload["tool_choice"] = json!("auto");
    }
    EscalationPayload {
        payload,
        images_stripped,
        tools_sent,
        messages_sent,
        current_date: date.map(|d| d.to_string()),
        reasoning_effort: effort.to_string(),
        max_tokens,
    }
}

/// Number of `image_url` parts actually present in a serialized payload.
pub fn count_image_parts(payload: &Value) -> usize {
    payload
        .get("messages")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .map(|msg| {
                    msg.get("content")
                        .and_then(|c| c.as_array())
                        .map(|parts| {
                            parts
                                .iter()
                                .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("image_url"))
                                .count()
                        })
                        .unwrap_or(0)
                })
                .sum::<usize>()
        })
        .unwrap_or(0)
}

/// Copy of a payload with `top_k` removed (used when the server rejects it).
pub fn without_top_k(payload: &Value) -> Value {
    let mut p = payload.clone();
    if let Some(obj) = p.as_object_mut() {
        obj.remove("top_k");
    }
    p
}

/// Interception result for `escalate_reasoning` tool calls.
#[derive(Debug, Clone, PartialEq)]
pub enum EscalationIntercept {
    /// Start an escalation with this reason.
    Trigger(String),
    /// An escalate call appeared where escalation must not run again (already
    /// escalated/attempted, or not the front-end model). It is dropped.
    Ignored,
    /// No escalate call was present.
    None,
}

/// Decide what to do with `escalate_reasoning` in the front-end model's tool
/// calls. Interception happens before normal tool dispatch: the call is
/// removed from `tool_calls` (so no synthetic `tool` result is sent back to
/// Bolt E4B) and only the first automatic escalation per user turn is allowed.
pub fn intercept_escalation_call(
    tool_calls: &mut Vec<ToolCall>,
    front_end_local: bool,
    enabled: bool,
    already_attempted: bool,
) -> EscalationIntercept {
    let mut found: Option<String> = None;
    tool_calls.retain(|call| {
        if call.function.name == ESCALATE_TOOL_NAME {
            if found.is_none() {
                found = Some(parse_reason(&call.function.arguments));
            }
            false
        } else {
            true
        }
    });
    match found {
        None => EscalationIntercept::None,
        Some(reason) if enabled && front_end_local && !already_attempted => {
            EscalationIntercept::Trigger(reason)
        }
        Some(_) => EscalationIntercept::Ignored,
    }
}

/// What to do when the escalation request failed before any output.
#[derive(Debug, Clone, PartialEq)]
pub enum FallbackChoice {
    /// Stay on the primary backend (the configured offline mode).
    Primary,
    /// No fallback: show an explicit notice and Retry only.
    None,
}

/// Fallback policy for an escalation failure. Only a failure before any text
/// streamed is eligible (no automatic restart after partial output), at most
/// one fallback per turn, and never in `error_only` mode.
pub fn choose_fallback(
    mode: crate::config::OfflineMode,
    kind: EscErrorKind,
    already_fallback: bool,
    partial: bool,
) -> FallbackChoice {
    let eligible = matches!(
        kind,
        EscErrorKind::Unreachable | EscErrorKind::Http5xx | EscErrorKind::FirstTokenTimeout
    );
    if mode == crate::config::OfflineMode::StayOnPrimary && eligible && !already_fallback && !partial {
        FallbackChoice::Primary
    } else {
        FallbackChoice::None
    }
}

/// Snake-case label of an error class for logs and notices.
pub fn error_kind_label(kind: EscErrorKind) -> &'static str {
    match kind {
        EscErrorKind::Unreachable => "unreachable",
        EscErrorKind::Http5xx => "http_5xx",
        EscErrorKind::Http4xx => "http_4xx",
        EscErrorKind::FirstTokenTimeout => "first_token_timeout",
        EscErrorKind::RequestTimeout => "request_timeout",
        EscErrorKind::StreamError => "stream_error",
        EscErrorKind::StreamIdleTimeout => "stream_idle_timeout",
    }
}

/// Notice shown inline when escalation failed before any output. Uses only the
/// configured escalation label.
pub fn failure_notice(escalation_label: &str, kind: EscErrorKind) -> String {
    match kind {
        EscErrorKind::Unreachable | EscErrorKind::Http5xx | EscErrorKind::FirstTokenTimeout => {
            format!("{escalation_label} unreachable")
        }
        EscErrorKind::RequestTimeout => format!("{escalation_label} timed out"),
        EscErrorKind::Http4xx => format!("{escalation_label} rejected the request"),
        EscErrorKind::StreamError => format!("{escalation_label} stream ended early"),
        EscErrorKind::StreamIdleTimeout => format!("{escalation_label} stream went silent"),
    }
}

/// Transparent offline notice: `<escalation_label> offline (<reason>) — answered on <primary_label>`.
pub fn offline_notice(escalation_label: &str, reason: &str, primary_label: &str) -> String {
    format!("{escalation_label} offline ({reason}) — answered on {primary_label}")
}

/// Notice appended when a stream failed after partial text was already shown.
pub fn stream_interrupted_notice(escalation_label: &str, reason: &str) -> String {
    format!("{escalation_label} stream interrupted ({reason})")
}

/// `escalation offline:` log line (no secrets).
pub fn log_offline(reason: &str, fast_bypass: bool, failover_ms: f64, mode: &str) -> String {
    format!(
        "escalation offline: reason={} fast_bypass={fast_bypass} failover_ms={failover_ms:.0} mode={mode}",
        if reason.trim().is_empty() { "unknown" } else { reason.trim() },
    )
}

/// Truncation notice: the model spent the whole budget on reasoning and
/// produced no final answer.
pub fn truncation_notice(finish_reason: Option<&str>, content: &str) -> Option<&'static str> {
    if finish_reason == Some("length") && content.trim().is_empty() {
        Some("Reasoning hit max_tokens")
    } else {
        None
    }
}

/// Route for the next request in this conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRoute {
    Local,
    Escalated,
}

/// Decide whether a new user turn should go straight to the escalated model
/// (sticky session) or stay local.
pub fn next_turn_route(state: &EscalationState, cfg: &EscalationConfig) -> TurnRoute {
    if cfg.enabled && cfg.sticky_after_escalation && state.sticky {
        TurnRoute::Escalated
    } else {
        TurnRoute::Local
    }
}

/// Back to Local / + New: forget sticky routing and the pinned date/effort.
pub fn reset_session(state: &mut EscalationState) {
    state.sticky = false;
    state.pinned_date = None;
    state.pinned_reasoning_effort = None;
}

/// Pin the session date and reasoning effort on first escalation (no change on
/// later escalations in the same session).
pub fn pin_session(
    state: &mut EscalationState,
    cfg: &EscalationConfig,
    today: &str,
    effort_override: Option<&str>,
) -> (Option<String>, String) {
    if cfg.pin_session_date && state.pinned_date.is_none() {
        state.pinned_date = Some(today.to_string());
    }
    let effort_param = cfg
        .reasoning_effort_param
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let default_effort = if cfg.reasoning_effort_levels.is_empty() {
        String::new()
    } else {
        cfg.default_reasoning_effort.trim().to_string()
    };
    let effort = if effort_param.is_none() {
        // No effort parameter configured: never inject one.
        state.pinned_reasoning_effort = None;
        String::new()
    } else if let Some(e) = effort_override.map(|e| e.trim().to_string()).filter(|e| !e.is_empty()) {
        // An explicit override (truncation recovery) replaces the pinned effort.
        state.pinned_reasoning_effort = Some(e.clone());
        e
    } else if cfg.pin_effort_per_session {
        if state.pinned_reasoning_effort.is_none() {
            state.pinned_reasoning_effort = Some(default_effort.clone());
        }
        state.pinned_reasoning_effort.clone().unwrap_or_default()
    } else {
        default_effort
    };
    let date = if cfg.pin_session_date {
        state.pinned_date.clone()
    } else {
        None
    };
    (date, effort)
}

/// Log line helpers (exact `key=value` format; never includes secrets).
pub fn log_trigger(source: &str, reason: &str, session_sticky: bool) -> String {
    format!("escalation trigger: source={source} reason={reason} session_sticky={session_sticky}")
}

pub fn log_target(
    host: &str,
    model: &str,
    reasoning_effort: &str,
    max_tokens: u32,
    tools: usize,
    images: usize,
    current_date: Option<&str>,
) -> String {
    format!(
        "escalation target: host={host} model={model} reasoning_effort={} max_tokens={max_tokens} tools={tools} images={images} current_date={}",
        if reasoning_effort.trim().is_empty() { "-" } else { reasoning_effort.trim() },
        current_date.unwrap_or("-"),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn log_finish(
    finish_reason: &str,
    ttft_ms: f64,
    total_ms: f64,
    prompt_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    tool_calls: usize,
    fallback: &str,
    offline_reason: &str,
    answered_by: &str,
) -> String {
    let num = |v: Option<u64>| v.map(|x| x.to_string()).unwrap_or_else(|| "-".into());
    let tok = |s: &str, dash: &str| {
        let t: String = s.split_whitespace().collect::<Vec<_>>().join("_");
        let t: String = t.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' }).collect();
        if t.trim_matches('_').is_empty() { dash.to_string() } else { t.trim_matches('_').to_string() }
    };
    format!(
        "escalation finish: finish_reason={} ttft_ms={ttft_ms:.0} total_ms={total_ms:.0} prompt_tokens={} cached_tokens={} completion_tokens={} tool_calls={tool_calls} fallback={fallback} offline_reason={} answered_by={}",
        if finish_reason.trim().is_empty() { "-" } else { finish_reason.trim() },
        num(prompt_tokens),
        num(cached_tokens),
        num(completion_tokens),
        tok(offline_reason, "none"),
        tok(answered_by, "none"),
    )
}

// ------------------------------------------------------------------ streaming

/// Error classes for escalation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscErrorKind {
    /// Connection refused/setup timeout before any response.
    Unreachable,
    /// Server answered HTTP 5xx.
    Http5xx,
    /// Server answered HTTP 4xx (other than a retryable top_k rejection).
    Http4xx,
    /// No first token within `first_token_timeout_ms`.
    FirstTokenTimeout,
    /// Overall request or mid-stream idle timeout.
    RequestTimeout,
    /// No stream activity within `stream_idle_timeout_ms` after output began.
    StreamIdleTimeout,
    /// Connection failed or the stream ended without completion.
    StreamError,
}

/// Events from an escalated stream, applied to the UI exactly like
/// [`ProviderEvent`]s but carrying timeout/error classes.
#[derive(Debug, Clone, PartialEq)]
pub enum EscEvent {
    ContentDelta(String),
    ContentSnapshot(String),
    ReasoningDelta(String),
    ReasoningSnapshot(String),
    Finished {
        finish_reason: Option<String>,
        tool_calls: Vec<ToolCall>,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        ttft_ms: Option<f64>,
        total_ms: f64,
        /// Model id reported by the backend's response/SSE `model` field.
        response_model: Option<String>,
    },
    Error {
        kind: EscErrorKind,
        message: String,
    },
}

/// Splits inline `<think>...</think>` out of streamed content into a separate
/// reasoning channel. Text that is not inside a think block is content.
#[derive(Debug, Default)]
pub struct ThinkSplitter {
    pending: String,
    in_think: bool,
}

const OPEN_THINK: &str = "<think>";
const CLOSE_THINK: &str = "</think>";

fn longest_suffix_prefix(s: &str, tag: &str) -> usize {
    let max = tag.len().min(s.len());
    for n in (1..=max).rev() {
        if s.is_char_boundary(s.len() - n) && s[s.len() - n..].eq_ignore_ascii_case(&tag[..n]) {
            return n;
        }
    }
    0
}

impl ThinkSplitter {
    /// Feed a content delta. Returns `(is_reasoning, text)` pieces in order.
    pub fn push(&mut self, chunk: &str) -> Vec<(bool, String)> {
        if !chunk.is_empty() {
            self.pending.push_str(chunk);
        }
        let mut out = Vec::new();
        loop {
            if self.in_think {
                if let Some(pos) = self.pending.find(CLOSE_THINK) {
                    if pos > 0 {
                        out.push((true, self.pending[..pos].to_string()));
                    }
                    self.pending.drain(..pos + CLOSE_THINK.len());
                    self.in_think = false;
                    continue;
                }
                let keep = longest_suffix_prefix(&self.pending, CLOSE_THINK);
                let emit = self.pending.len() - keep;
                if emit > 0 {
                    out.push((true, self.pending[..emit].to_string()));
                    self.pending.drain(..emit);
                }
                break;
            } else {
                if let Some(pos) = self.pending.find(OPEN_THINK) {
                    if pos > 0 {
                        out.push((false, self.pending[..pos].to_string()));
                    }
                    self.pending.drain(..pos + OPEN_THINK.len());
                    self.in_think = true;
                    continue;
                }
                let keep = longest_suffix_prefix(&self.pending, OPEN_THINK);
                let emit = self.pending.len() - keep;
                if emit > 0 {
                    out.push((false, self.pending[..emit].to_string()));
                    self.pending.drain(..emit);
                }
                break;
            }
        }
        out
    }

    /// Flush whatever is left (an unclosed `<think>` counts as reasoning).
    pub fn finish(&mut self) -> Vec<(bool, String)> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let s = std::mem::take(&mut self.pending);
        vec![(self.in_think, s)]
    }
}

fn split_full(text: &str) -> (String, String) {
    let mut sp = ThinkSplitter::default();
    let mut parts = sp.push(text);
    parts.extend(sp.finish());
    let mut content = String::new();
    let mut reasoning = String::new();
    for (is_r, t) in parts {
        if is_r {
            reasoning.push_str(&t);
        } else {
            content.push_str(&t);
        }
    }
    (content, reasoning)
}

/// SSE state machine for the escalated endpoint: parses `delta.reasoning_content`,
/// falls back to inline `<think>...</think>` in `delta.content`, assembles
/// streamed `delta.tool_calls`, usage and `finish_reason`.
#[derive(Default)]
pub struct EscalationStream {
    state: StreamState,
    think: ThinkSplitter,
    finished: bool,
    emitted_any: bool,
}

impl EscalationStream {
    pub fn new() -> Self {
        Self::default()
    }

    /// True when any content or reasoning text has been emitted.
    pub fn partial(&self) -> bool {
        self.emitted_any
    }

    pub fn done(&self) -> bool {
        self.finished || self.state.error.is_some()
    }

    /// Feed one SSE `data:` payload; returns events in order.
    pub fn feed_payload(&mut self, payload: &str) -> Vec<EscEvent> {
        let mut out = Vec::new();
        if self.finished || self.state.error.is_some() {
            return out;
        }
        for ev in self.state.feed_payload(payload) {
            match ev {
                ProviderEvent::ContentDelta(t) => {
                    for (is_reasoning, text) in self.think.push(&t) {
                        self.push_piece(&mut out, is_reasoning, text, false);
                    }
                }
                ProviderEvent::ContentSnapshot(t) => {
                    self.think = ThinkSplitter::default();
                    let (c, r) = split_full(&t);
                    if !c.is_empty() {
                        self.emitted_any = true;
                        out.push(EscEvent::ContentSnapshot(c));
                    }
                    if !r.is_empty() {
                        self.emitted_any = true;
                        out.push(EscEvent::ReasoningSnapshot(r));
                    }
                }
                ProviderEvent::ReasoningDelta(t) => {
                    if !t.is_empty() {
                        self.emitted_any = true;
                        out.push(EscEvent::ReasoningDelta(t));
                    }
                }
                ProviderEvent::ReasoningSnapshot(t) => {
                    if !t.is_empty() {
                        self.emitted_any = true;
                        out.push(EscEvent::ReasoningSnapshot(t));
                    }
                }
                ProviderEvent::Finished { .. } => {}
                ProviderEvent::Error { message } => {
                    out.push(EscEvent::Error { kind: EscErrorKind::StreamError, message });
                }
            }
        }
        if let Some(err) = self.state.error.take() {
            out.push(EscEvent::Error { kind: EscErrorKind::StreamError, message: err });
            return out;
        }
        if self.state.done && !self.finished {
            self.finalize(&mut out);
        }
        out
    }

    fn push_piece(&mut self, out: &mut Vec<EscEvent>, is_reasoning: bool, text: String, snapshot: bool) {
        if text.is_empty() {
            return;
        }
        self.emitted_any = true;
        out.push(match (is_reasoning, snapshot) {
            (true, false) => EscEvent::ReasoningDelta(text),
            (true, true) => EscEvent::ReasoningSnapshot(text),
            (false, false) => EscEvent::ContentDelta(text),
            (false, true) => EscEvent::ContentSnapshot(text),
        });
    }

    fn finalize(&mut self, out: &mut Vec<EscEvent>) {
        if self.finished {
            return;
        }
        for (is_reasoning, text) in self.think.finish() {
            self.push_piece(out, is_reasoning, text, false);
        }
        let mut tool_calls = self.state.tool_calls().to_vec();
        for tc in &mut tool_calls {
            if tc.id.is_empty() {
                tc.id = format!("call_{}", crate::chat::new_id());
            }
            if tc.kind.is_empty() {
                tc.kind = "function".into();
            }
        }
        self.finished = true;
        out.push(EscEvent::Finished {
            finish_reason: self.state.finish_reason().map(|s| s.to_string()),
            tool_calls,
            prompt_tokens: self.state.prompt_tokens(),
            completion_tokens: self.state.completion_tokens(),
            cached_tokens: self.state.usage().cached_tokens,
            ttft_ms: None,
            total_ms: 0.0,
            response_model: self.state.response_model().map(|s| s.to_string()),
        });
    }
}

#[derive(Clone)]
pub struct EscalationClient {
    client: reqwest::Client,
    chat_url: String,
    api_key: Option<String>,
    extra_headers: Vec<(String, String)>,
    idle_timeout: Duration,
}

impl EscalationClient {
    pub fn new(cfg: &EscalationConfig, api_key: Option<String>) -> Result<Self, String> {
        crate::ensure_tls_provider();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(cfg.connect_timeout_ms.max(1)))
            .tcp_nodelay(true)
            .no_proxy()
            .build()
            .map_err(|e| format!("escalation HTTP client: {e}"))?;
        Ok(Self::with_client(cfg, api_key, client))
    }

    /// Build around an existing pooled client (e.g. the breaker's cached-IP
    /// client) so the hot path shares one connection pool per backend role.
    pub fn with_client(cfg: &EscalationConfig, api_key: Option<String>, client: reqwest::Client) -> Self {
        let extra_headers = cfg
            .extra_headers
            .iter()
            .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty())
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        Self {
            client,
            chat_url: crate::config::escalation_chat_url(cfg),
            api_key,
            extra_headers,
            idle_timeout: Duration::from_millis(cfg.stream_idle_timeout_ms.max(50)),
        }
    }

    pub fn chat_url(&self) -> &str {
        &self.chat_url
    }

    fn post(&self, payload: &Value) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .post(&self.chat_url)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        for (k, v) in &self.extra_headers {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(v),
            ) {
                req = req.header(name, val);
            }
        }
        if let Some(key) = &self.api_key {
            if !key.trim().is_empty() {
                req = req.bearer_auth(key.trim());
            }
        }
        req.body(serde_json::to_vec(payload).unwrap_or_default())
    }

    /// POST the escalated request and stream events. Handles `top_k` rejection
    /// once (HTTP 400 mentioning top_k -> retry without top_k), connect/first
    /// token/overall timeouts, and HTTP error classification.
    pub async fn stream_chat<F>(
        &self,
        payload: &Value,
        first_token_timeout: Duration,
        request_timeout: Duration,
        emit: F,
    ) where
        F: FnMut(EscEvent) + Send,
    {
        let mut capture = crate::provider::WireCapture::default();
        self.stream_chat_capture(payload, first_token_timeout, request_timeout, emit, &mut capture)
            .await;
    }

    /// Like [`EscalationClient::stream_chat`], additionally recording raw SSE
    /// payloads and any untruncated HTTP error body into `capture`.
    pub async fn stream_chat_capture<F>(
        &self,
        payload: &Value,
        first_token_timeout: Duration,
        request_timeout: Duration,
        mut emit: F,
        capture: &mut crate::provider::WireCapture,
    ) where
        F: FnMut(EscEvent) + Send,
    {
        let started = Instant::now();
        let deadline = started + request_timeout;
        let mut attempt = payload.clone();
        let mut retried_top_k = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                emit(EscEvent::Error {
                    kind: EscErrorKind::FirstTokenTimeout,
                    message: "escalation timed out before the request was sent".into(),
                });
                return;
            }
            let wait = first_token_timeout.min(remaining);
            let resp = match tokio::time::timeout(wait, self.post(&attempt).send()).await {
                Err(_) => {
                    emit(EscEvent::Error {
                        kind: EscErrorKind::FirstTokenTimeout,
                        message: format!("no response within {} ms", first_token_timeout.as_millis()),
                    });
                    return;
                }
                Ok(Err(e)) => {
                    emit(EscEvent::Error {
                        kind: EscErrorKind::Unreachable,
                        message: friendly_error(&e),
                    });
                    return;
                }
                Ok(Ok(r)) => r,
            };
            let status = resp.status();
            if status.is_success() {
                self.consume(resp, started, deadline, first_token_timeout, emit, capture).await;
                return;
            }
            let body = resp.text().await.unwrap_or_default();
            capture.http_status = Some(status.as_u16());
            capture.http_error_body = Some(body.clone());
            let lower = body.to_ascii_lowercase();
            // Backend rejects unknown sampling fields: retry once without top_k.
            if status.as_u16() == 400
                && !retried_top_k
                && attempt.get("top_k").is_some()
                && lower.contains("top_k")
            {
                retried_top_k = true;
                attempt = without_top_k(&attempt);
                continue;
            }
            let snippet: String = body.chars().take(300).collect();
            // Structured, redacted view of the rejection: HTTP status plus a
            // single-line truncated body (no headers, no credentials).
            let flat = redact_error_body(&snippet);
            crate::logging::warn(&format!(
                "escalation http error: status={} body_chars={} body={}",
                status.as_u16(),
                body.chars().count(),
                if flat.is_empty() { "-" } else { flat.as_str() }
            ));
            let kind = if status.as_u16() >= 500 {
                EscErrorKind::Http5xx
            } else {
                EscErrorKind::Http4xx
            };
            emit(EscEvent::Error {
                kind,
                message: format!("HTTP {}: {}", status.as_u16(), snippet.trim()),
            });
            return;
        }
    }

    async fn consume<F>(
        &self,
        resp: reqwest::Response,
        started: Instant,
        deadline: Instant,
        first_token_timeout: Duration,
        mut emit: F,
        capture: &mut crate::provider::WireCapture,
    ) where
        F: FnMut(EscEvent) + Send,
    {
        let mut bytes = resp.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut stream = EscalationStream::new();
        let mut ttft_ms: Option<f64> = None;
        let mut last_activity = Instant::now();
        loop {
            let now = Instant::now();
            let idle_deadline = if ttft_ms.is_none() {
                started + first_token_timeout
            } else {
                last_activity + self.idle_timeout
            };
            let wake = deadline.min(idle_deadline);
            let wait = wake.saturating_duration_since(now);
            let next = match tokio::time::timeout(wait, bytes.next()).await {
                Err(_) => {
                    let kind = if ttft_ms.is_none() {
                        EscErrorKind::FirstTokenTimeout
                    } else {
                        EscErrorKind::StreamIdleTimeout
                    };
                    emit(EscEvent::Error {
                        kind,
                        message: format!("timed out after {} ms", started.elapsed().as_millis()),
                    });
                    return;
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    emit(EscEvent::Error {
                        kind: EscErrorKind::StreamError,
                        message: format!("stream error: {e}"),
                    });
                    return;
                }
                Ok(Some(Ok(chunk))) => chunk,
            };
            last_activity = Instant::now();
            for payload in decoder.feed(&next) {
                capture.raw_sse.push(payload.clone());
                for mut ev in stream.feed_payload(&payload) {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    match &mut ev {
                        EscEvent::ContentDelta(t) | EscEvent::ReasoningDelta(t) => {
                            if !t.is_empty() && ttft_ms.is_none() {
                                ttft_ms = Some(elapsed_ms);
                            }
                        }
                        EscEvent::ContentSnapshot(_) | EscEvent::ReasoningSnapshot(_) => {
                            if ttft_ms.is_none() {
                                ttft_ms = Some(elapsed_ms);
                            }
                        }
                        EscEvent::Finished { ttft_ms: t, total_ms, .. } => {
                            *t = ttft_ms;
                            *total_ms = elapsed_ms;
                        }
                        EscEvent::Error { .. } => {}
                    }
                    emit(ev);
                }
                if stream.done() {
                    break;
                }
            }
            if stream.done() {
                return;
            }
        }

        // Clean EOF: flush any unterminated final event.
        for payload in decoder.finish() {
            capture.raw_sse.push(payload.clone());
            for mut ev in stream.feed_payload(&payload) {
                let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                if let EscEvent::Finished { ttft_ms: t, total_ms, .. } = &mut ev {
                    *t = ttft_ms;
                    *total_ms = elapsed_ms;
                }
                emit(ev);
            }
        }
        if !stream.done() {
            emit(EscEvent::Error {
                kind: EscErrorKind::StreamError,
                message: "The response stream ended unexpectedly.".into(),
            });
        }
    }
}

/// Single-line, bounded error-body text for logs: line breaks folded to spaces
/// and long opaque runs (keys, tokens, base64) replaced so no secret can leak.
fn redact_error_body(body: &str) -> String {
    let flat = body.replace('\r', " ").replace('\n', " ").replace('\t', " ");
    let mut out = String::new();
    let mut run = String::new();
    let opaque = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=');
    let flush = |run: &mut String, out: &mut String| {
        if run.chars().count() >= 32 {
            out.push_str("[redacted]");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in flat.chars() {
        if opaque(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    let trimmed = out.trim();
    trimmed.chars().take(300).collect()
}

fn friendly_error(e: &reqwest::Error) -> String {
    if e.is_connect() {
        "connection failed or refused".into()
    } else if e.is_timeout() {
        "connection timed out".into()
    } else {
        format!("request failed: {e}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ImageAttachment;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn img(w: u32, h: u32) -> ImageAttachment {
        ImageAttachment { mime: "image/jpeg".into(), data_b64: "AAAA".into(), width: w, height: h, label: None }
    }

    fn full_tools() -> Vec<Value> {
        let mut t = crate::tools::specs();
        t.extend(crate::research::specs());
        t
    }

    fn name_of(spec: &Value) -> &str {
        spec.pointer("/function/name").and_then(|n| n.as_str()).unwrap_or("")
    }

    // ---------------------------------------------------------- request translation

    #[test]
    fn build_payload_translates_configured_parameters_and_pins_date() {
        let mut cfg = EscalationConfig::default();
        cfg.model = "mock-escalation".into();
        cfg.reasoning_effort_in_template_kwargs = false;
        let msgs = vec![
            ChatMessage::user("earlier question"),
            ChatMessage::assistant("earlier answer"),
            ChatMessage::user("Find the tension in cable AB."),
        ];
        let p = build_payload(
            &cfg,
            "high",
            8192,
            Some("2026-12-28"),
            &msgs,
            "You are Saccade.\nEscalate to another model when needed.\nUse tools.",
            Some(&full_tools()),
            VisionModel::Qwen35,
        );
        let v = &p.payload;
        assert_eq!(v["model"], "mock-escalation");
        assert_eq!(v["temperature"], 1.0);
        assert_eq!(v["top_p"], 0.95);
        assert_eq!(v["top_k"], 64);
        assert_eq!(v["max_tokens"], 8192);
        assert_eq!(v["reasoning_effort"], "high");
        assert_eq!(v["stream"], true);
        assert_eq!(v["stream_options"]["include_usage"], true);
        assert_eq!(v["chat_template_kwargs"]["current_date"], "2026-12-28");
        // Raw user text forwarded verbatim, not paraphrased.
        let last = v["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["content"], "Find the tension in cable AB.");
        // System prompt has escalation instructions removed.
        let sys = v["messages"][0]["content"].as_str().unwrap();
        assert!(sys.contains("You are Saccade."));
        assert!(!sys.to_lowercase().contains("escalate"));
        // Tools: every real non-routing tool, plus return_to_primary only.
        let names: Vec<&str> = v["tools"].as_array().unwrap().iter().map(name_of).collect();
        let all_tools = full_tools();
        let real: Vec<&str> = all_tools
            .iter()
            .map(name_of)
            .filter(|n| !is_routing_meta_tool(n))
            .collect();
        assert_eq!(names.len(), real.len() + 1, "all real tools + return_to_primary");
        for want in real {
            assert!(names.contains(&want), "missing {want}");
        }
        for want in ["sympy", "math", "calculator", "web_search", "read_webpage", "search_arxiv", "read_arxiv", "search_files", "read_text_file", "open_url", "type_text", "capture_screen", "search_pubmed", "return_to_primary"] {
            assert!(names.contains(&want), "missing {want}");
        }
        assert!(!names.contains(&"escalate_reasoning"));
        assert!(!names.contains(&"request_more_tools"));
        assert_eq!(p.tools_sent, names.len());
        assert_eq!(p.current_date.as_deref(), Some("2026-12-28"));
    }

    #[test]
    fn payload_places_reasoning_effort_in_template_kwargs_when_configured() {
        let mut cfg = EscalationConfig::default();
        cfg.reasoning_effort_in_template_kwargs = true;
        let p = build_payload(&cfg, "high", 8192, Some("2026-12-28"), &[ChatMessage::user("hi")], "sys", None, VisionModel::Qwen35);
        assert_eq!(p.payload["chat_template_kwargs"]["reasoning_effort"], "high");
        assert_eq!(p.payload["chat_template_kwargs"]["current_date"], "2026-12-28");
        assert!(p.payload.get("reasoning_effort").is_none());
    }

    #[test]
    fn payload_strips_images_when_vision_is_disabled_and_keeps_them_when_enabled() {
        // Escalation accepts images unless the configured backend says otherwise.
        let cfg = EscalationConfig::default();
        assert!(cfg.supports_images);
        let msgs = vec![ChatMessage::user("look").with_images(vec![img(2560, 1600)])];
        let p = build_payload(&cfg, "high", 8192, None, &msgs, "sys", None, VisionModel::Qwen35);
        assert_eq!(p.images_stripped, 0);
        assert!(p.payload.to_string().contains("image_url"));

        let mut cfg2 = cfg.clone();
        cfg2.supports_images = false;
        let p2 = build_payload(&cfg2, "high", 8192, None, &msgs, "sys", None, VisionModel::Qwen35);
        assert_eq!(p2.images_stripped, 1);
        let content = &p2.payload["messages"][1]["content"];
        assert_eq!(content, "look");
        assert!(!p2.payload.to_string().contains("image_url"));
    }

    #[test]
    fn payload_keeps_full_history_by_default_and_never_forwards_historical_reasoning() {
        let cfg = EscalationConfig::default();
        assert_eq!(cfg.history_cap, 0, "default sends the full conversation");
        let mut a = ChatMessage::assistant("visible answer");
        a.reasoning = Some("SECRET-REASONING-TEXT".into());
        let mut msgs = vec![ChatMessage::user("old question"), a];
        for i in 0..40 {
            msgs.push(ChatMessage::user(&format!("filler turn {i} {}", "x".repeat(600))));
            msgs.push(ChatMessage::assistant("ok"));
        }
        msgs.push(ChatMessage::user("current question"));
        let p = build_payload(&cfg, "high", 8192, None, &msgs, "sys", None, VisionModel::Qwen35);
        let body = p.payload.to_string();
        assert!(!body.contains("SECRET-REASONING-TEXT"));
        assert!(body.contains("current question"));
        assert!(body.contains("old question"), "earlier turns must be forwarded");
        let api = p.payload["messages"].as_array().unwrap();
        assert_eq!(api.len(), msgs.len() + 1, "full history + system prompt, nothing sliced");

        // An explicit positive cap is still an opt-in limit.
        let mut capped = EscalationConfig::default();
        capped.history_cap = 512;
        let p2 = build_payload(&capped, "high", 8192, None, &msgs, "sys", None, VisionModel::Qwen35);
        let api2 = p2.payload["messages"].as_array().unwrap();
        assert!(api2.len() < msgs.len() + 1, "explicit cap trims older turns");
        assert_eq!(api2.last().unwrap()["content"], "current question");
    }

    /// Regression: a sticky escalation follow-up must see the whole prior turn
    /// (user, assistant tool call, tool result, assistant answer) in order.
    #[test]
    fn sticky_followup_forwards_prior_tool_turn_and_all_real_tools() {
        let cfg = EscalationConfig::default();
        let call = ToolCall {
            id: "call_price_1".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall {
                name: "web_search".into(),
                arguments: r#"{"query":"widget price"}"#.into(),
            },
        };
        let mut tool_result = ChatMessage::tool("call_price_1", "Result: Widget costs $19.99 at ExampleStore.");
        let _ = &mut tool_result;
        let mut assistant_call = ChatMessage::assistant("");
        assistant_call.tool_calls = vec![call.clone()];
        let msgs = vec![
            ChatMessage::user("Find widget prices near me"),
            assistant_call,
            tool_result,
            ChatMessage::assistant("HERE is the full summary of prices..."),
            ChatMessage::user("what's the lowest price?"),
        ];
        let p = build_payload(&cfg, "high", 8192, Some("2026-12-28"), &msgs, "You are Saccade.
TOOLS ARE ENABLED. escalate_reasoning is available.", Some(&full_tools()), VisionModel::Qwen35);
        let api = p.payload["messages"].as_array().unwrap();
        let roles: Vec<&str> = api.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "tool", "assistant", "user"], "full ordered conversation: {roles:?}");
        assert_eq!(api[1]["content"], "Find widget prices near me");
        assert_eq!(api[2]["tool_calls"][0]["function"]["name"], "web_search");
        assert_eq!(api[2]["tool_calls"][0]["id"], "call_price_1");
        assert_eq!(api[3]["tool_call_id"], "call_price_1");
        assert!(api[3]["content"].as_str().unwrap().contains("$19.99"));
        assert!(api[4]["content"].as_str().unwrap().contains("lowest price?") == false);
        assert_eq!(api[5]["content"], "what's the lowest price?");
        // The escalated model sees every real tool (including web_search) but
        // never the primary routing meta-tools.
        let tools: Vec<&str> = p.payload["tools"].as_array().unwrap().iter().map(name_of).collect();
        for want in ["web_search", "read_webpage", "open_url", "capture_screen", "search_pubmed", "sympy"] {
            assert!(tools.contains(&want), "missing real tool {want}");
        }
        assert!(!tools.contains(&"request_more_tools"));
        assert!(!tools.contains(&"escalate_reasoning"));
    }

    #[test]
    fn escalation_tool_set_equals_primary_full_real_tools() {
        use crate::config::{RoutingConfig, TierTools};
        use crate::tool_tiers::ToolTiers;
        let all = full_tools();
        let routing = RoutingConfig::default();
        assert_eq!(routing.tool_tiers.full, TierTools::All);
        let tiers = ToolTiers::build(&routing, &all, true, true);
        let primary_full: Vec<String> = tiers
            .specs_for_turn(crate::decision::ToolTier::Full, false)
            .iter()
            .map(|s| name_of(s).to_string())
            .filter(|n| !is_routing_meta_tool(n))
            .collect();
        let cfg = EscalationConfig::default();
        let escalation: Vec<String> = forwarded_tools(&all, &cfg)
            .iter()
            .map(|s| name_of(s).to_string())
            .filter(|n| !is_routing_meta_tool(n) && n != RETURN_TO_PRIMARY_TOOL)
            .collect();
        assert!(!primary_full.is_empty());
        assert_eq!(escalation.len(), primary_full.len());
        for name in &primary_full {
            assert!(escalation.contains(name), "escalation missing real primary tool {name}");
        }
        for name in &escalation {
            assert!(primary_full.contains(name), "escalation has a tool primary full lacks: {name}");
        }
        // No routing meta-tools leak into escalation, and return_to_primary is
        // appended only when enabled.
        assert!(!escalation.iter().any(|n| is_routing_meta_tool(n)));
        let full = forwarded_tools(&all, &cfg).iter().map(|s| name_of(s).to_string()).collect::<Vec<_>>();
        assert!(full.contains(&RETURN_TO_PRIMARY_TOOL.to_string()));
        let mut off = cfg.clone();
        off.supports_return_to_primary_tool = false;
        let without: Vec<String> = forwarded_tools(&all, &off).iter().map(|s| name_of(s).to_string()).collect();
        assert!(!without.contains(&RETURN_TO_PRIMARY_TOOL.to_string()));
        assert_eq!(without.len(), full.len() - 1);
        // Exact parity also holds in a built payload.
        let p = build_payload(&cfg, "high", 8192, None, &[ChatMessage::user("q")], "sys", Some(&all), VisionModel::Qwen35);
        assert_eq!(p.tools_sent, full.len());
    }

    #[test]
    fn outbound_summary_lists_roles_chars_tools_model_and_effort() {
        let mut cfg = EscalationConfig::default();
        cfg.model = "mock-target".into();
        let mut call = ChatMessage::assistant("");
        call.tool_calls = vec![ToolCall {
            id: "call_x".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall { name: "calculator".into(), arguments: "{}".into() },
        }];
        let msgs = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant("hello there"),
            call,
            ChatMessage::tool("call_x", "tool output text"),
            ChatMessage::user("next?"),
        ];
        let p = build_payload(&cfg, "high", 8192, None, &msgs, "SYS", Some(&full_tools()), VisionModel::Qwen35);
        let line = log_outbound(&cfg, &p);
        assert!(line.starts_with("escalation outbound: msg_count="), "{line}");
        assert!(line.contains("roles=sys:3,user:2,asst:11,asst:0,tool:16,user:5"), "{line}");
        assert!(line.contains("tools=24"), "{line}");
        assert!(line.contains("web_search"), "{line}");
        assert!(line.contains("model=mock-target"), "{line}");
        assert!(line.contains("effort=high"), "{line}");
        // No prompt bodies in the log line.
        assert!(!line.contains("hello there"));
        assert!(!line.contains("tool output text"));
    }

    #[test]
    fn routing_meta_history_is_stripped_without_touching_real_turns() {
        let mut meta_call = ChatMessage::assistant("");
        meta_call.tool_calls = vec![ToolCall {
            id: "m1".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall { name: "request_more_tools".into(), arguments: r#"{"tier":"full"}"#.into() },
        }];
        let mut mixed = ChatMessage::assistant("working");
        mixed.tool_calls = vec![
            ToolCall {
                id: "m2".into(),
                kind: "function".into(),
                function: crate::chat::FunctionCall { name: "escalate_reasoning".into(), arguments: r#"{"reason":"unsure"}"#.into() },
            },
            ToolCall {
                id: "c2".into(),
                kind: "function".into(),
                function: crate::chat::FunctionCall { name: "calculator".into(), arguments: r#"{"expression":"1+1"}"#.into() },
            },
        ];
        let mut msgs = vec![
            ChatMessage::user("u1"),
            meta_call,
            ChatMessage::assistant("kept answer"),
            mixed,
            ChatMessage::tool("c2", "2"),
            ChatMessage::user("u2"),
        ];
        let removed = strip_routing_meta_history(&mut msgs);
        assert_eq!(removed, 2);
        let roles: Vec<Role> = msgs.iter().map(|m| m.role.clone()).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant, Role::Assistant, Role::Tool, Role::User]);
        assert_eq!(msgs[1].content, "kept answer");
        assert_eq!(msgs[2].content, "working");
        assert_eq!(msgs[2].tool_calls.len(), 1);
        assert_eq!(msgs[2].tool_calls[0].function.name, "calculator");
        assert_eq!(msgs[3].tool_call_id.as_deref(), Some("c2"));
    }

    #[test]
    fn routing_meta_tool_results_are_dropped_with_their_calls() {
        let mut meta_call = ChatMessage::assistant("");
        meta_call.tool_calls = vec![ToolCall {
            id: "m1".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall { name: "escalate_reasoning".into(), arguments: "{}".into() },
        }];
        let mut msgs = vec![
            ChatMessage::user("u1"),
            meta_call,
            ChatMessage::tool("m1", "meta result"),
            ChatMessage::user("u2"),
        ];
        let removed = strip_routing_meta_history(&mut msgs);
        assert_eq!(removed, 1);
        let roles: Vec<Role> = msgs.iter().map(|m| m.role.clone()).collect();
        assert_eq!(roles, vec![Role::User, Role::User]);
        let api = crate::chat::messages_to_api("", &msgs);
        assert!(!api.iter().any(|m| m["role"] == "tool"));
    }

    #[test]
    fn forwarded_tools_rejects_escalate_reasoning_even_if_configured() {
        let mut cfg = EscalationConfig::default();
        cfg.forward_tools.push("escalate_reasoning".into());
        let names: Vec<String> = forwarded_tools(&full_tools(), &cfg).iter().map(|s| name_of(s).to_string()).collect();
        assert!(!names.iter().any(|n| n == "escalate_reasoning"));
        // Validation refuses that configuration too.
        let mut c = crate::config::Config::default();
        c.backends.escalation.forward_tools.push("escalate_reasoning".into());
        assert!(c.validate().iter().any(|e| e.contains("escalate_reasoning")));
    }

    // ---------------------------------------------------------- interception & loop guard

    fn escalate_call() -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall {
                name: ESCALATE_TOOL_NAME.into(),
                arguments: r#"{"reason":"multi_step_math"}"#.into(),
            },
        }
    }

    #[test]
    fn interception_triggers_once_and_never_returns_a_tool_result() {
        let mut calls = vec![escalate_call()];
        let r = intercept_escalation_call(&mut calls, true, true, false);
        assert_eq!(r, EscalationIntercept::Trigger("multi_step_math".into()));
        assert!(calls.is_empty(), "the escalate call must be removed (no synthetic tool result)");

        // Same turn, a second appearance is ignored (max 1 auto escalation).
        let mut calls = vec![escalate_call()];
        let r = intercept_escalation_call(&mut calls, true, true, true);
        assert_eq!(r, EscalationIntercept::Ignored);
        assert!(calls.is_empty());

        // Escalated or fallback route: ignored.
        let mut calls = vec![escalate_call()];
        assert_eq!(intercept_escalation_call(&mut calls, false, true, false), EscalationIntercept::Ignored);
        assert!(calls.is_empty());

        // Disabled: call dropped, no escalation.
        let mut calls = vec![escalate_call()];
        assert_eq!(intercept_escalation_call(&mut calls, true, false, false), EscalationIntercept::Ignored);

        // Unknown reason degrades to unsure.
        let mut bad = vec![ToolCall {
            id: "c".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall { name: ESCALATE_TOOL_NAME.into(), arguments: r#"{"reason":"whatever"}"#.into() },
        }];
        assert_eq!(intercept_escalation_call(&mut bad, true, true, false), EscalationIntercept::Trigger("unsure".into()));
    }

    #[test]
    fn return_to_primary_clears_sticky_state_and_keeps_other_calls() {
        let spec = return_to_primary_spec();
        assert_eq!(spec["function"]["name"], "return_to_primary");
        let mut calls = vec![
            ToolCall {
                id: "r".into(),
                kind: "function".into(),
                function: crate::chat::FunctionCall {
                    name: RETURN_TO_PRIMARY_TOOL.into(),
                    arguments: r#"{"reason":"needs local desktop tools"}"#.into(),
                },
            },
            ToolCall {
                id: "s".into(),
                kind: "function".into(),
                function: crate::chat::FunctionCall { name: "sympy".into(), arguments: "{}".into() },
            },
        ];
        // On an escalated turn with the tool enabled: return to primary.
        assert_eq!(
            intercept_return_call(&mut calls, true, true),
            ReturnIntercept::Return("needs_local_desktop_tools".into())
        );
        // The control call is consumed; ordinary calls are untouched.
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "sympy");

        // Disabled or not on an escalated turn: ignored and consumed.
        let mut calls = vec![ToolCall {
            id: "r".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall {
                name: RETURN_TO_PRIMARY_TOOL.into(),
                arguments: r#"{"reason":"back"}"#.into(),
            },
        }];
        assert_eq!(intercept_return_call(&mut calls, true, false), ReturnIntercept::Ignored);
        assert!(calls.is_empty());
        let mut calls = vec![ToolCall {
            id: "r".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall {
                name: RETURN_TO_PRIMARY_TOOL.into(),
                arguments: "{}".into(),
            },
        }];
        assert_eq!(intercept_return_call(&mut calls, false, true), ReturnIntercept::Ignored);
        assert!(calls.is_empty());
        // No call present.
        let mut none = Vec::new();
        assert_eq!(intercept_return_call(&mut none, true, true), ReturnIntercept::None);

        // Returning clears sticky routing plus the pinned date/effort, so the
        // next turn routes to the primary backend again.
        let mut cfg = EscalationConfig::default();
        cfg.enabled = true;
        let mut st = EscalationState::default();
        st.sticky = true;
        pin_session(&mut st, &cfg, "2026-12-28", Some("high"));
        assert_eq!(next_turn_route(&st, &cfg), TurnRoute::Escalated);
        reset_session(&mut st);
        assert_eq!(next_turn_route(&st, &cfg), TurnRoute::Local);
        assert!(!st.sticky);
        assert!(st.pinned_date.is_none());
        assert!(st.pinned_reasoning_effort.is_none());
    }

    #[test]
    fn normal_tool_calls_survive_interception() {
        let mut calls = vec![
            ToolCall { id: "c1".into(), kind: "function".into(), function: crate::chat::FunctionCall { name: "sympy".into(), arguments: "{}".into() } },
            escalate_call(),
        ];
        // On the escalated route an escalate call is ignored but the real call stays.
        assert_eq!(intercept_escalation_call(&mut calls, false, true, false), EscalationIntercept::Ignored);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "sympy");
    }

    // ---------------------------------------------------------- SSE parser

    fn sse(chunks: &[Value]) -> Vec<EscEvent> {
        let mut st = EscalationStream::new();
        let mut out = Vec::new();
        for c in chunks {
            let payload = if c == "[DONE]" {
                "data: [DONE]\n\n".to_string()
            } else {
                format!("data: {c}\n\n")
            };
            for p in crate::sse::SseDecoder::new().feed(payload.as_bytes()) {
                out.extend(st.feed_payload(&p));
            }
        }
        out
    }

    fn delta(d: Value, finish: Option<&str>) -> Value {
        json!({"choices":[{"delta":d,"finish_reason":finish}]})
    }

    fn assemble_esc(events: &[EscEvent]) -> (String, String, Vec<ToolCall>, Option<String>) {
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut calls = Vec::new();
        let mut finish = None;
        for ev in events {
            match ev {
                EscEvent::ContentDelta(t) => content.push_str(t),
                EscEvent::ContentSnapshot(t) => { content.clear(); content.push_str(t); }
                EscEvent::ReasoningDelta(t) => reasoning.push_str(t),
                EscEvent::ReasoningSnapshot(t) => { reasoning.clear(); reasoning.push_str(t); }
                EscEvent::Finished { finish_reason, tool_calls, .. } => {
                    finish = finish_reason.clone();
                    calls = tool_calls.clone();
                }
                EscEvent::Error { .. } => {}
            }
        }
        (content, reasoning, calls, finish)
    }

    #[test]
    fn sse_parses_reasoning_content_and_finishes_length_with_empty_content() {
        let chunks = vec![
            delta(json!({"reasoning_content":"thinking hard..."}), None),
            delta(json!({"reasoning_content":" still thinking"}), None),
            delta(json!({}), Some("length")),
            json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":8192}}),
            json!("[DONE]"),
        ];
        let events = sse(&chunks);
        let (content, reasoning, calls, finish) = assemble_esc(&events);
        assert_eq!(content, "");
        assert_eq!(reasoning, "thinking hard... still thinking");
        assert!(calls.is_empty());
        assert_eq!(finish.as_deref(), Some("length"));
        let fin = events.iter().find_map(|e| match e {
            EscEvent::Finished { prompt_tokens, completion_tokens, .. } => Some((*prompt_tokens, *completion_tokens)),
            _ => None,
        });
        assert_eq!(fin, Some((Some(120), Some(8192))));
        assert_eq!(truncation_notice(finish.as_deref(), &content), Some("Reasoning hit max_tokens"));
        assert_eq!(truncation_notice(Some("stop"), &content), None);
    }

    #[test]
    fn sse_inline_think_blocks_are_split_from_content_across_chunks() {
        let chunks = vec![
            delta(json!({"content":"<thi"}), None),
            delta(json!({"content":"nk>Let me check: 2+2=4"}), None),
            delta(json!({"content":"</think>\nThe answer is 4."}), None),
            delta(json!({}), Some("stop")),
            json!("[DONE]"),
        ];
        let events = sse(&chunks);
        let (content, reasoning, _, finish) = assemble_esc(&events);
        assert_eq!(content, "\nThe answer is 4.");
        assert_eq!(reasoning, "Let me check: 2+2=4");
        assert_eq!(finish.as_deref(), Some("stop"));
        // No think tags leak into content.
        assert!(!content.contains("think"));
    }

    #[test]
    fn sse_inline_think_unclosed_is_flushed_as_reasoning() {
        let (content, reasoning) = split_full("abc <think>unfinished reasoning");
        assert_eq!(content, "abc ");
        assert_eq!(reasoning, "unfinished reasoning");
        let (c2, r2) = split_full("plain text only");
        assert_eq!((c2.as_str(), r2.as_str()), ("plain text only", ""));
    }

    #[test]
    fn sse_assembles_fragmented_tool_calls() {
        let chunks = vec![
            delta(json!({"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"sym","arguments":"{\"expression\":"}}]}), None),
            delta(json!({"tool_calls":[{"index":0,"function":{"name":"py","arguments":"\"x^2\""}}]}), None),
            delta(json!({"tool_calls":[{"index":0,"function":{"arguments":",\"operation\":\"simplify\"}"}}]}), None),
            delta(json!({}), Some("tool_calls")),
            json!("[DONE]"),
        ];
        let events = sse(&chunks);
        let (_, _, calls, finish) = assemble_esc(&events);
        assert_eq!(finish.as_deref(), Some("tool_calls"));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_abc");
        assert_eq!(calls[0].function.name, "sympy");
        assert_eq!(calls[0].function.arguments, r#"{"expression":"x^2","operation":"simplify"}"#);
    }

    // ---------------------------------------------------------- sticky session state

    #[test]
    fn sticky_routing_survives_follow_up_turns_until_reset() {
        let mut cfg = EscalationConfig::default();
        cfg.enabled = true;
        let mut st = EscalationState::default();
        assert_eq!(next_turn_route(&st, &cfg), TurnRoute::Local);
        st.sticky = true;
        assert_eq!(next_turn_route(&st, &cfg), TurnRoute::Escalated);
        // Back to Local / + New resets sticky, pinned date and effort.
        reset_session(&mut st);
        assert_eq!(next_turn_route(&st, &cfg), TurnRoute::Local);
        assert!(st.pinned_date.is_none() && st.pinned_reasoning_effort.is_none());

        let mut cfg_off = cfg.clone();
        cfg_off.sticky_after_escalation = false;
        let st2 = EscalationState { sticky: true, ..Default::default() };
        assert_eq!(next_turn_route(&st2, &cfg_off), TurnRoute::Local);
    }

    #[test]
    fn session_date_and_reasoning_effort_stay_pinned_across_turns() {
        let cfg = EscalationConfig::default();
        let mut st = EscalationState::default();
        let (date, effort) = pin_session(&mut st, &cfg, "2026-12-28", None);
        assert_eq!(date.as_deref(), Some("2026-12-28"));
        assert_eq!(effort, "low");
        // Next day / changed config: still the pinned session values.
        let mut cfg2 = cfg.clone();
        cfg2.default_reasoning_effort = "high".into();
        let (date2, effort2) = pin_session(&mut st, &cfg2, "2026-12-29", None);
        assert_eq!(date2.as_deref(), Some("2026-12-28"));
        assert_eq!(effort2, "low");
        // Volatile date pinning disabled: no date sent.
        let mut cfg3 = cfg.clone();
        cfg3.pin_session_date = false;
        let mut st3 = EscalationState::default();
        let (date3, _) = pin_session(&mut st3, &cfg3, "2026-12-28", None);
        assert!(date3.is_none());
    }

    // ---------------------------------------------------------- fallback policy

    #[test]
    fn fallback_policy_only_falls_back_before_partial_output_and_once() {
        use crate::config::OfflineMode;
        // stay_on_primary: pre-output network/5xx/first-token failures resolve
        // to the primary backend.
        assert_eq!(
            choose_fallback(OfflineMode::StayOnPrimary, EscErrorKind::Unreachable, false, false),
            FallbackChoice::Primary
        );
        assert_eq!(
            choose_fallback(OfflineMode::StayOnPrimary, EscErrorKind::Http5xx, false, false),
            FallbackChoice::Primary
        );
        assert_eq!(
            choose_fallback(OfflineMode::StayOnPrimary, EscErrorKind::FirstTokenTimeout, false, false),
            FallbackChoice::Primary
        );
        // No fallback after partial text streamed.
        assert_eq!(
            choose_fallback(OfflineMode::StayOnPrimary, EscErrorKind::RequestTimeout, false, true),
            FallbackChoice::None
        );
        assert_eq!(
            choose_fallback(OfflineMode::StayOnPrimary, EscErrorKind::StreamError, false, true),
            FallbackChoice::None
        );
        // No fallback loop.
        assert_eq!(
            choose_fallback(OfflineMode::StayOnPrimary, EscErrorKind::Unreachable, true, false),
            FallbackChoice::None
        );
        // Client-side rejection never falls over.
        assert_eq!(
            choose_fallback(OfflineMode::StayOnPrimary, EscErrorKind::Http4xx, false, false),
            FallbackChoice::None
        );
        // error_only: explicit notice + Retry only, never another backend.
        assert_eq!(
            choose_fallback(OfflineMode::ErrorOnly, EscErrorKind::Unreachable, false, false),
            FallbackChoice::None
        );
    }

    // ---------------------------------------------------------- logs

    #[test]
    fn log_lines_match_the_required_format_and_omit_secrets() {
        let t = log_trigger("auto", "statics_physics", true);
        assert_eq!(t, "escalation trigger: source=auto reason=statics_physics session_sticky=true");
        let tgt = log_target("192.0.2.10:8001", "mock-escalation", "high", 8192, 9, 0, Some("2026-12-28"));
        assert_eq!(
            tgt,
            "escalation target: host=192.0.2.10:8001 model=mock-escalation reasoning_effort=high max_tokens=8192 tools=9 images=0 current_date=2026-12-28"
        );
        let fin = log_finish("stop", 1234.4, 5678.9, Some(1200), Some(800), Some(321), 2, "none", "none", "mock-escalation");
        assert_eq!(
            fin,
            "escalation finish: finish_reason=stop ttft_ms=1234 total_ms=5679 prompt_tokens=1200 cached_tokens=800 completion_tokens=321 tool_calls=2 fallback=none offline_reason=none answered_by=mock-escalation"
        );
        let fb = log_finish("unreachable", 0.0, 2500.0, None, None, None, 0, "primary", "unreachable", "mock-primary");
        assert!(fb.contains("fallback=primary"));
        assert!(fb.contains("offline_reason=unreachable"));
        assert!(fb.contains("answered_by=mock-primary"));
        // host_of and a secret never appear in any log helper.
        assert_eq!(host_of("http://192.0.2.10:8001/v1"), "192.0.2.10:8001");
        assert_eq!(host_of("https://example.test:443/v1"), "example.test:443");
        let mut cfg = EscalationConfig::default();
        cfg.api_key_env = Some("SOME_SECRET_ENV".into());
        let everything = format!("{t} {tgt} {fin} {fb}");
        assert!(!everything.contains("SOME_SECRET_ENV"));
        assert!(!everything.to_lowercase().contains("authorization"));
        assert!(!everything.contains("bearer"));
    }

    // ---------------------------------------------------------- live mock HTTP

    fn mock_server(responses: Vec<Vec<Vec<u8>>>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for chunks in responses {
                let Ok((mut sock, _)) = listener.accept() else { return };
                let mut buf = [0u8; 16384];
                let _ = sock.read(&mut buf);
                for chunk in chunks {
                    if sock.write_all(&chunk).is_err() {
                        break;
                    }
                    let _ = sock.flush();
                }
            }
        });
        (format!("http://{addr}/v1"), handle)
    }

    fn sse_response(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    fn http_status(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    fn client_for(base_url: &str) -> EscalationClient {
        let mut cfg = EscalationConfig::default();
        cfg.base_url = base_url.into();
        EscalationClient::new(&cfg, None).unwrap()
    }

    fn esc_stream(client: &EscalationClient, payload: &Value, first_ms: u64, total_ms: u64) -> Vec<EscEvent> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut events = Vec::new();
        rt.block_on(async {
            client
                .stream_chat(payload, Duration::from_millis(first_ms), Duration::from_millis(total_ms), |ev| events.push(ev))
                .await;
        });
        events
    }

    #[test]
    fn http_stream_end_to_end_and_headers() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"plan\"}}],\"usage\":null}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"final answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":12}}}\n\n",
            "data: [DONE]\n\n"
        );
        let (url, handle) = mock_server(vec![vec![sse_response(body)]]);
        let client = client_for(&url);
        let payload = json!({"model":"m","messages":[],"stream":true});
        let events = esc_stream(&client, &payload, 3000, 5000);
        let (content, reasoning, _, finish) = assemble_esc(&events);
        assert_eq!(content, "final answer");
        assert_eq!(reasoning, "plan");
        assert_eq!(finish.as_deref(), Some("stop"));
        let fin = events.iter().find_map(|e| match e {
            EscEvent::Finished { ttft_ms, total_ms, prompt_tokens, completion_tokens, cached_tokens, .. } =>
                Some((*ttft_ms, *total_ms, *prompt_tokens, *completion_tokens, *cached_tokens)),
            _ => None,
        }).unwrap();
        assert!(fin.0.is_some());
        assert!(fin.1 >= fin.0.unwrap());
        assert_eq!((fin.2, fin.3, fin.4), (Some(50), Some(7), Some(12)));
        handle.join().unwrap();
    }

    #[test]
    fn http_connection_refused_is_unreachable() {
        // Bind and immediately drop to get a closed port.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let client = client_for(&format!("http://127.0.0.1:{port}/v1"));
        let events = esc_stream(&client, &json!({"model":"m"}), 1500, 3000);
        assert!(events.iter().any(|e| matches!(e, EscEvent::Error { kind: EscErrorKind::Unreachable, .. })));
    }

    #[test]
    fn http_5xx_is_http5xx_and_400_with_top_k_retries_without_top_k() {
        let (url, handle) = mock_server(vec![
            vec![http_status("500 Internal Server Error", r#"{"error":"backend down"}"#)],
            vec![http_status("400 Bad Request", r#"{"error":"unknown parameter top_k"}"#)],
            vec![sse_response("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")],
        ]);
        let client = client_for(&url);
        let payload = json!({"model":"m","top_k":64,"messages":[]});
        let evs = esc_stream(&client, &payload, 3000, 5000);
        assert!(evs.iter().any(|e| matches!(e, EscEvent::Error { kind: EscErrorKind::Http5xx, .. })));

        // One call: 400 top_k rejection then success on retry without top_k.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut events = Vec::new();
        rt.block_on(async {
            client.stream_chat(&payload, Duration::from_millis(3000), Duration::from_millis(5000), |ev| events.push(ev)).await;
        });
        let (content, _, _, finish) = assemble_esc(&events);
        assert_eq!(content, "ok");
        assert_eq!(finish.as_deref(), Some("stop"));
        assert!(!events.iter().any(|e| matches!(e, EscEvent::Error { .. })));
        handle.join().unwrap();
    }

    #[test]
    fn http_first_token_timeout_is_classified_and_not_partial() {
        // Server accepts and never sends a byte.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let Ok((sock, _)) = listener.accept() else { return };
            let _keep = sock;
            std::thread::sleep(std::time::Duration::from_millis(600));
        });
        let client = client_for(&format!("http://{addr}/v1"));
        let events = esc_stream(&client, &json!({"model":"m"}), 150, 3000);
        assert!(events.iter().any(|e| matches!(e, EscEvent::Error { kind: EscErrorKind::FirstTokenTimeout, .. })));
        assert!(!events.iter().any(|e| matches!(e, EscEvent::Finished { .. })));
        handle.join().unwrap();
    }

    #[test]
    fn http_mid_stream_timeout_keeps_partial_text() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
        // A response whose Content-Length is larger than what we send, then hangs.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else { return };
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 9999\r\nConnection: close\r\n\r\n");
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(body.as_bytes());
            let _ = sock.flush();
            std::thread::sleep(std::time::Duration::from_millis(700));
        });
        let client = client_for(&format!("http://{addr}/v1"));
        let events = esc_stream(&client, &json!({"model":"m"}), 250, 3000);
        let (content, _, _, _) = assemble_esc(&events);
        assert_eq!(content, "partial");
        assert!(events.iter().any(|e| matches!(e, EscEvent::Error { kind: EscErrorKind::RequestTimeout | EscErrorKind::StreamError, .. })));
        handle.join().unwrap();
    }

    #[test]
    fn auth_header_comes_from_the_configured_environment_variable() {
        // Capture the Authorization header the server receives.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else { return };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = tx.send(req);
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let _ = sock.write_all(&sse_response(body));
        });
        let var = "SACCADE_ESCALATION_TEST_KEY_XYZ";
        unsafe { std::env::set_var(var, "shhh-secret-value"); }
        let mut cfg = EscalationConfig::default();
        cfg.base_url = format!("http://{addr}/v1");
        cfg.api_key_env = Some(var.into());
        let key = resolve_api_key(&cfg);
        assert_eq!(key.as_deref(), Some("shhh-secret-value"));
        // Extra headers come only from config: configure one and see it sent.
        cfg.extra_headers.insert("X-Test-Priority".into(), "1".into());
        let client = EscalationClient::new(&cfg, key).unwrap();
        let _ = esc_stream(&client, &json!({"model":"m"}), 3000, 5000);
        let req = rx.recv().unwrap();
        assert!(req.to_ascii_lowercase().contains("authorization: bearer shhh-secret-value"), "request headers: {req}");
        assert!(
            req.to_ascii_lowercase().contains("x-test-priority: 1"),
            "configured extra header must be sent: {req}"
        );
        handle.join().unwrap();
        unsafe { std::env::remove_var(var); }

        // Unset / empty env var -> no Authorization header and no key.
        let mut cfg2 = EscalationConfig::default();
        cfg2.api_key_env = Some("SACCADE_ESCALATION_DEFINITELY_UNSET".into());
        assert_eq!(resolve_api_key(&cfg2), None);
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let (tx2, rx2) = std::sync::mpsc::channel();
        let h2 = std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener2.accept() else { return };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).unwrap_or(0);
            let _ = tx2.send(String::from_utf8_lossy(&buf[..n]).to_string());
            let _ = sock.write_all(&sse_response("data: [DONE]\n\n"));
        });
        cfg2.base_url = format!("http://{addr2}/v1");
        let client2 = EscalationClient::new(&cfg2, resolve_api_key(&cfg2)).unwrap();
        let _ = esc_stream(&client2, &json!({"model":"m"}), 3000, 5000);
        let req2 = rx2.recv().unwrap();
        assert!(!req2.to_ascii_lowercase().contains("authorization"));
        h2.join().unwrap();
    }
}
