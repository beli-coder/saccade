//! OpenAI-compatible local inference client (streaming chat completions, model discovery).
//!
//! Scope is local-only by design: the URL must point at the loopback interface.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::chat::{ChatMessage, FunctionCall, ToolCall, messages_to_api};
use crate::config::is_local_endpoint;
use crate::sse::SseDecoder;
use crate::stream::{TextStream, TextUpdate, apply as apply_text_update};

#[derive(Clone, Debug)]
pub struct ChatParams {
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
    /// Optional API field name for the reasoning toggle (empty = send nothing).
    pub reasoning_param: String,
    pub reasoning_on_value: String,
    /// Value sent for `reasoning_param` when reasoning is off (empty = send nothing).
    pub reasoning_off_value: String,
    pub reasoning: bool,
    /// Whether to advertise tools.
    pub tools: bool,
    /// FLM `image-max-tokens` value (Gemma 4 family vision budget); 0 = omit.
    pub image_max_tokens: u32,
}

/// Timing and KV-cache figures reported by FastFlowLM in the final usage
/// chunk of a streamed response (`stream_options.include_usage: true`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageMetrics {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub active_kv_tokens: Option<u64>,
    pub prefill_duration_ttft: Option<f64>,
    pub decoding_duration: Option<f64>,
    pub prefill_speed_tps: Option<f64>,
    pub decoding_speed_tps: Option<f64>,
    /// Backend-specific extras kept verbatim when the usage chunk carries them
    /// (e.g. prefix-cache and speculative-decoding figures). Null when absent.
    pub flm_prefix_cache: Option<Value>,
    pub dflash: Option<Value>,
}

impl UsageMetrics {
    pub fn is_empty(&self) -> bool {
        self.prompt_tokens.is_none()
            && self.completion_tokens.is_none()
            && self.cached_tokens.is_none()
            && self.active_kv_tokens.is_none()
            && self.prefill_duration_ttft.is_none()
            && self.decoding_duration.is_none()
            && self.prefill_speed_tps.is_none()
            && self.decoding_speed_tps.is_none()
            && self.flm_prefix_cache.is_none()
            && self.dflash.is_none()
    }

    /// One-line debug/trace summary of the backend speed figures.
    pub fn log_line(&self) -> String {
        fn num(v: Option<u64>) -> String {
            v.map(|x| x.to_string()).unwrap_or_else(|| "-".into())
        }
        fn fnum(v: Option<f64>) -> String {
            v.map(|x| format!("{x:.2}")).unwrap_or_else(|| "-".into())
        }
        let extras = match (&self.flm_prefix_cache, &self.dflash) {
            (None, None) => String::new(),
            _ => format!(
                " flm_prefix_cache={} dflash={}",
                self.flm_prefix_cache.as_ref().map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                self.dflash.as_ref().map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
            ),
        };
        format!(
            "decoding_speed_tps={} prefill_speed_tps={} prefill_duration_ttft={} decoding_duration={} cached_tokens={} active_kv_tokens={} prompt_tokens={} completion_tokens={}{extras}",
            fnum(self.decoding_speed_tps),
            fnum(self.prefill_speed_tps),
            fnum(self.prefill_duration_ttft),
            fnum(self.decoding_duration),
            num(self.cached_tokens),
            num(self.active_kv_tokens),
            num(self.prompt_tokens),
            num(self.completion_tokens),
        )
    }
}

/// Raw wire capture for one request (used by the headless bench audit).
///
/// `raw_sse` holds each SSE `data:` payload exactly as decoded (JSON text or
/// `[DONE]`), in arrival order. `http_error_body` holds the untruncated body of
/// a non-success HTTP response; callers must redact secrets before writing it.
#[derive(Clone, Debug, Default)]
pub struct WireCapture {
    pub raw_sse: Vec<String>,
    pub http_error_body: Option<String>,
    pub http_status: Option<u16>,
}

/// Events emitted while one streaming request is in flight.
///
/// Text arrives in one of two explicit forms so consumers never have to guess:
/// `*Delta` is new text to append exactly once, `*Snapshot` is the complete
/// text so far and replaces the buffer. Answer text, reasoning text and tool
/// calls are separate channels; a single request owns one buffer per channel.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    /// Append this text to the answer.
    ContentDelta(String),
    /// Replace the whole answer with this cumulative snapshot.
    ContentSnapshot(String),
    /// Append this text to the reasoning channel.
    ReasoningDelta(String),
    /// Replace the whole reasoning channel with this snapshot.
    ReasoningSnapshot(String),
    Finished {
        finish_reason: Option<String>,
        tool_calls: Vec<ToolCall>,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        /// FLM timing/KV figures from the usage chunk (present when the
        /// backend sends `stream_options.include_usage`).
        usage: Option<UsageMetrics>,
        /// Model id reported by the backend's response/SSE `model` field, if
        /// the endpoint sends one. Used only for attribution/display.
        response_model: Option<String>,
    },
    Error { message: String },
}

/// State machine that turns SSE `data:` payloads into [`ProviderEvent`]s.
///
/// One instance belongs to exactly one request: it owns the only authoritative
/// answer and reasoning buffers for that generation, so consecutive requests
/// can never share or inherit text. It accepts both incremental-token and
/// cumulative-snapshot framing (see [`crate::stream`]) and keeps tool-call
/// fragments in their own channel, separate from answer and reasoning.
#[derive(Debug, Default)]
pub struct StreamState {
    content: TextStream,
    reasoning: TextStream,
    tool_calls: Vec<ToolCall>,
    /// One argument stream per tool call index, so fragmented or snapshot-framed
    /// argument text is assembled exactly once.
    tool_arg_streams: Vec<TextStream>,
    finish_reason: Option<String>,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    usage: UsageMetrics,
    /// The `[DONE]` completion marker was seen.
    pub done: bool,
    /// Backend-reported error message, if any.
    pub error: Option<String>,
    /// First non-empty top-level `model` id seen in an SSE payload.
    response_model: Option<String>,
}

impl StreamState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one SSE `data:` payload (the text after `data:`). Returns the events
    /// to emit, in order. Malformed or partially received JSON is ignored and
    /// the stream continues; `[DONE]` marks completion; an `error` object stops
    /// the stream with `error` set.
    pub fn feed_payload(&mut self, payload: &str) -> Vec<ProviderEvent> {
        let mut out = Vec::new();
        if self.done || self.error.is_some() {
            return out;
        }
        let trimmed = payload.trim();
        if trimmed == "[DONE]" {
            self.done = true;
            return out;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            // Partial JSON (still being reassembled) or a keep-alive line.
            return out;
        };
        if let Some(m) = v.get("model").and_then(|m| m.as_str()).map(str::trim).filter(|m| !m.is_empty()) {
            if self.response_model.is_none() {
                self.response_model = Some(m.to_string());
            }
        }
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("backend reported an error");
            self.error = Some(msg.to_string());
            return out;
        }
        if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
            if let Some(p) = usage.get("prompt_tokens").and_then(|x| x.as_u64()) {
                self.prompt_tokens = Some(p);
                self.usage.prompt_tokens = Some(p);
            }
            if let Some(c) = usage.get("completion_tokens").and_then(|x| x.as_u64()) {
                self.completion_tokens = Some(c);
                self.usage.completion_tokens = Some(c);
            }
            // FLM extensions: cached prompt tokens, active KV context, TTFT and
            // decode speed. Absent on other OpenAI-compatible servers.
            if let Some(c) = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|x| x.as_u64())
                .or_else(|| usage.get("cached_tokens").and_then(|x| x.as_u64()))
            {
                self.usage.cached_tokens = Some(c);
            }
            if let Some(k) = usage.get("active_kv_tokens").and_then(|x| x.as_u64()) {
                self.usage.active_kv_tokens = Some(k);
            }
            for (key, slot) in [
                ("prefill_duration_ttft", &mut self.usage.prefill_duration_ttft),
                ("decoding_duration", &mut self.usage.decoding_duration),
                ("prefill_speed_tps", &mut self.usage.prefill_speed_tps),
                ("decoding_speed_tps", &mut self.usage.decoding_speed_tps),
            ] {
                if let Some(v) = usage.get(key).and_then(|x| x.as_f64()) {
                    *slot = Some(v);
                }
            }
            if let Some(v) = usage.get("flm_prefix_cache").filter(|v| !v.is_null()) {
                self.usage.flm_prefix_cache = Some(v.clone());
            }
            if let Some(v) = usage.get("dflash").filter(|v| !v.is_null()) {
                self.usage.dflash = Some(v.clone());
            }
        }
        let Some(choice) = v.get("choices").and_then(|c| c.as_array()).and_then(|c| c.first()) else {
            return out;
        };
        if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
            self.finish_reason = Some(fr.to_string());
        }
        let Some(delta) = choice.get("delta") else {
            return out;
        };

        if let Some(t) = delta.get("content").and_then(|c| c.as_str()) {
            if let Some(update) = self.content.push(t) {
                out.push(match update {
                    TextUpdate::Delta(s) => ProviderEvent::ContentDelta(s),
                    TextUpdate::Snapshot(s) => ProviderEvent::ContentSnapshot(s),
                });
            }
        }

        // Some backends emit both `reasoning_content` and `reasoning` with the
        // same text; take one channel only so reasoning is never doubled.
        let reasoning = delta
            .get("reasoning_content")
            .and_then(|c| c.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| delta.get("reasoning").and_then(|c| c.as_str()));
        if let Some(t) = reasoning {
            if let Some(update) = self.reasoning.push(t) {
                out.push(match update {
                    TextUpdate::Delta(s) => ProviderEvent::ReasoningDelta(s),
                    TextUpdate::Snapshot(s) => ProviderEvent::ReasoningSnapshot(s),
                });
            }
        }

        if let Some(tcs) = delta.get("tool_calls").and_then(|c| c.as_array()) {
            for (pos, tc) in tcs.iter().enumerate() {
                let index = tc
                    .get("index")
                    .and_then(|i| i.as_u64())
                    .unwrap_or(pos as u64) as usize;
                while self.tool_calls.len() <= index {
                    self.tool_calls.push(ToolCall::default());
                }
                while self.tool_arg_streams.len() <= index {
                    self.tool_arg_streams.push(TextStream::new());
                }
                let slot = &mut self.tool_calls[index];
                if let Some(id) = tc.get("id").and_then(|i| i.as_str()) {
                    if !id.is_empty() {
                        slot.id = id.to_string();
                    }
                }
                if let Some(t) = tc.get("type").and_then(|t| t.as_str()) {
                    if !t.is_empty() {
                        slot.kind = t.to_string();
                    }
                }
                if let Some(func) = tc.get("function") {
                    if let Some(n) = func.get("name").and_then(|n| n.as_str()) {
                        slot.function.name.push_str(n);
                    }
                    if let Some(a) = func.get("arguments").and_then(|a| a.as_str()) {
                        if let Some(update) = self.tool_arg_streams[index].push(a) {
                            apply_text_update(&mut slot.function.arguments, update);
                        }
                    }
                }
            }
        }
        out
    }

    /// Complete answer text received so far.
    pub fn content(&self) -> &str {
        self.content.text()
    }

    /// Complete reasoning text received so far.
    pub fn reasoning(&self) -> &str {
        self.reasoning.text()
    }

    pub fn tool_calls(&self) -> &[ToolCall] {
        &self.tool_calls
    }

    pub fn finish_reason(&self) -> Option<&str> {
        self.finish_reason.as_deref()
    }

    pub fn prompt_tokens(&self) -> Option<u64> {
        self.prompt_tokens
    }

    pub fn completion_tokens(&self) -> Option<u64> {
        self.completion_tokens
    }

    pub fn usage(&self) -> &UsageMetrics {
        &self.usage
    }

    /// Model id reported by the backend in the response payload, if any.
    pub fn response_model(&self) -> Option<&str> {
        self.response_model.as_deref()
    }

    /// True when the stream reached a terminal state (`[DONE]`, error, or a
    /// finish_reason/usage-only frame that followed it).
    pub fn is_terminal(&self) -> bool {
        self.done || self.error.is_some() || self.finish_reason.is_some()
    }
}

#[derive(Clone)]
pub struct Provider {
    client: reqwest::Client,
    base_url: String,
    chat_url: String,
    models_url: String,
    api_key: Option<String>,
}

impl Provider {
    pub fn new(base_url: &str, api_key: Option<String>) -> Result<Self, String> {
        crate::ensure_tls_provider();
        let trimmed = base_url.trim().trim_end_matches('/').to_string();
        if !is_local_endpoint(&trimmed) {
            return Err(
                "Saccade only talks to a local backend (127.0.0.1, localhost or ::1)".into(),
            );
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(1500))
            // Localhost latency: disable Nagle so small SSE/request writes are
            // not delayed by delayed-ACK (~40 ms stalls observed on Windows).
            .tcp_nodelay(true)
            // Keep the loopback keep-alive connection warm across turns.
            .pool_idle_timeout(Duration::from_secs(300))
            .pool_max_idle_per_host(4)
            .no_proxy()
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        let chat_url = format!("{}/chat/completions", trimmed);
        let models_url = format!("{}/models", trimmed);
        Ok(Self {
            client,
            base_url: trimmed,
            chat_url,
            models_url,
            api_key,
        })
    }

    /// Build the primary client from the configured `primary` backend profile.
    /// Any OpenAI-compatible HTTP endpoint is accepted; the URL is normalized
    /// through the shared `config::*_url` helpers so a `/v1` base is never
    /// double-prefixed. The HTTP pool is private to this role.
    pub fn from_backend(cfg: &crate::config::BackendConfig, api_key: Option<String>) -> Result<Self, String> {
        crate::ensure_tls_provider();
        let chat_url = crate::config::primary_chat_url(cfg);
        let models_url = crate::config::primary_models_url(cfg);
        let base_url = cfg.base_url.trim().trim_end_matches('/').to_string();
        let client = crate::remote_health::build_primary_client(cfg.connect_timeout_ms);
        Ok(Self {
            client,
            base_url,
            chat_url,
            models_url,
            api_key,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn chat_url(&self) -> &str {
        &self.chat_url
    }

    pub fn models_url(&self) -> &str {
        &self.models_url
    }

    /// Warm the pooled localhost connection at startup (GET /models, errors
    /// ignored). The client itself is reused for the life of the app.
    pub async fn warm(&self) {
        let _ = self.list_models().await;
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) if !key.trim().is_empty() => req.bearer_auth(key.trim()),
            _ => req,
        }
    }

    /// GET /models. Returns model identifiers in server order.
    pub async fn list_models(&self) -> Result<Vec<String>, String> {
        let url = self.models_url.clone();
        let resp = self
            .auth(self.client.get(&url))
            .send()
            .await
            .map_err(|e| friendly_transport_error(&e, &self.base_url))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "backend returned HTTP {}: {}",
                status.as_u16(),
                snippet(&body)
            ));
        }
        let body: Value = resp.json().await.map_err(|e| format!("invalid /models response: {e}"))?;
        let mut out = Vec::new();
        if let Some(arr) = body.get("data").and_then(|d| d.as_array()) {
            for item in arr {
                if let Some(id) = item.get("id").and_then(|i| i.as_str()) {
                    out.push(id.to_string());
                }
            }
        }
        Ok(out)
    }

    /// POST /chat/completions with `stream: true`; emits text deltas/snapshots,
    /// then exactly one terminal event (`Finished` or `Error`).
    ///
    /// The stream is assembled by a fresh [`StreamState`] per call: incremental
    /// tokens are appended once, cumulative snapshots replace the buffer, and a
    /// stream that dies mid-way keeps its partial text and reports an error.
    pub async fn stream_chat<F>(&self, payload: &Value, mut emit: F)
    where
        F: FnMut(ProviderEvent) + Send,
    {
        let body = match serde_json::to_vec(payload) {
            Ok(b) => b,
            Err(e) => {
                emit(ProviderEvent::Error { message: format!("could not serialize request: {e}") });
                return;
            }
        };
        match self.post_chat_bytes(&body).await {
            Ok(resp) => self.consume_stream(resp, emit).await,
            Err(message) => emit(ProviderEvent::Error { message }),
        }
    }

    /// POST a pre-serialized `/chat/completions` body and return once response
    /// headers arrive. This is the exact point the turnaround budget ends (the
    /// request is on the wire; FLM prefill/decode happens afterwards).
    pub async fn post_chat_bytes(&self, body: &[u8]) -> Result<reqwest::Response, String> {
        self.post_chat_bytes_timed(body.to_vec(), Arc::new(std::sync::OnceLock::new())).await
    }

    /// Like [`Provider::post_chat_bytes`], but records the instant the request
    /// body is handed to the HTTP stack (hyper polls it while writing the POST).
    /// That is the exact end of the tool-call turnaround budget: it does not
    /// wait for the backend's response headers, prefill or decode.
    pub async fn post_chat_bytes_timed(
        &self,
        body: Vec<u8>,
        sent: Arc<std::sync::OnceLock<std::time::Instant>>,
    ) -> Result<reqwest::Response, String> {
        let mut capture = WireCapture::default();
        self.post_chat_bytes_timed_capture(body, sent, &mut capture).await
    }

    /// Like [`Provider::post_chat_bytes_timed`], but also records the raw
    /// untruncated error body / status on a non-success response into `capture`.
    pub async fn post_chat_bytes_timed_capture(
        &self,
        body: Vec<u8>,
        sent: Arc<std::sync::OnceLock<std::time::Instant>>,
        capture: &mut WireCapture,
    ) -> Result<reqwest::Response, String> {
        let url = self.chat_url.clone();
        let mut pending = Some(body);
        let stream = futures_util::stream::once(async move {
            let bytes = pending.take().unwrap_or_default();
            let _ = sent.set(std::time::Instant::now());
            Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(bytes))
        });
        let req = self
            .auth(self.client.post(&url))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(reqwest::Body::wrap_stream(stream));
        let resp = req
            .send()
            .await
            .map_err(|e| friendly_transport_error(&e, &self.base_url))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            capture.http_status = Some(status.as_u16());
            capture.http_error_body = Some(body.clone());
            return Err(http_error_message(status.as_u16(), &body));
        }
        Ok(resp)
    }

    /// Decode an in-flight streaming response into [`ProviderEvent`]s.
    pub async fn consume_stream<F>(&self, resp: reqwest::Response, emit: F)
    where
        F: FnMut(ProviderEvent) + Send,
    {
        let mut capture = WireCapture::default();
        self.consume_stream_capture(resp, emit, &mut capture).await;
    }

    /// Same as [`Provider::consume_stream`], additionally recording every raw
    /// SSE `data:` payload into `capture.raw_sse`.
    pub async fn consume_stream_capture<F>(
        &self,
        resp: reqwest::Response,
        mut emit: F,
        capture: &mut WireCapture,
    ) where
        F: FnMut(ProviderEvent) + Send,
    {
        let mut stream = resp.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut state = StreamState::new();
        let mut stream_error: Option<String> = None;

        'outer: while let Some(chunk) = stream.next().await {
            let bytes = match chunk {
                Ok(b) => b,
                Err(e) => {
                    // Interrupted connection mid-response: keep partial text and
                    // report the failure below.
                    stream_error = Some(friendly_transport_error(&e, &self.base_url));
                    break;
                }
            };
            for payload in decoder.feed(&bytes) {
                capture.raw_sse.push(payload.clone());
                for ev in state.feed_payload(&payload) {
                    emit(ev);
                }
                if state.done || state.error.is_some() {
                    break 'outer;
                }
            }
        }

        // The stream ended without a completion marker: flush an event that was
        // not terminated by a blank line, then decide whether the end was clean.
        if !state.done && state.error.is_none() && state.finish_reason.is_none() && stream_error.is_none() {
            for payload in decoder.finish() {
                capture.raw_sse.push(payload.clone());
                for ev in state.feed_payload(&payload) {
                    emit(ev);
                }
                if state.done || state.error.is_some() {
                    break;
                }
            }
            if !state.done && state.error.is_none() && state.finish_reason.is_none() {
                stream_error =
                    Some("The response stream ended unexpectedly. Press Retry to continue.".into());
            }
        }

        if let Some(message) = state.error.take().or(stream_error) {
            // Partial content has already been emitted; the UI keeps it visible.
            emit(ProviderEvent::Error { message });
            return;
        }

        let mut tool_calls = std::mem::take(&mut state.tool_calls);
        for tc in &mut tool_calls {
            if tc.id.is_empty() {
                tc.id = format!("call_{}", crate::chat::new_id());
            }
            if tc.kind.is_empty() {
                tc.kind = "function".into();
            }
        }
        let usage = if state.usage.is_empty() { None } else { Some(state.usage.clone()) };
        emit(ProviderEvent::Finished {
            finish_reason: state.finish_reason,
            tool_calls,
            prompt_tokens: state.prompt_tokens,
            completion_tokens: state.completion_tokens,
            usage,
            response_model: state.response_model.clone(),
        });
    }
}

pub fn build_payload(params: &ChatParams, api_messages: Vec<Value>, tools: Option<&[Value]>) -> Value {
    let mut payload = json!({
        "model": params.model,
        "messages": api_messages,
        "stream": true,
        // Always ask for the final usage chunk: it carries FLM's timing and KV
        // cache figures (decoding_speed_tps, prefill_duration_ttft, cached_tokens,
        // active_kv_tokens) which Saccade logs for every response.
        "stream_options": {"include_usage": true},
        "temperature": params.temperature,
        "max_tokens": params.max_tokens,
    });
    if !params.reasoning_param.trim().is_empty() {
        let val = if params.reasoning {
            params.reasoning_on_value.trim()
        } else {
            params.reasoning_off_value.trim()
        };
        if !val.is_empty() {
            // Numeric values are sent as numbers, "true"/"false" as booleans, else strings.
            payload[params.reasoning_param.trim()] = match val.parse::<f64>() {
                Ok(n) if n.fract() == 0.0 => json!(n as i64),
                Ok(n) => json!(n),
                Err(_) if val.eq_ignore_ascii_case("true") => json!(true),
                Err(_) if val.eq_ignore_ascii_case("false") => json!(false),
                Err(_) => json!(val),
            };
        }
    }
    if params.tools {
        if let Some(tools) = tools {
            if !tools.is_empty() {
                payload["tools"] = Value::Array(tools.to_vec());
                payload["tool_choice"] = json!("auto");
            }
        }
    }
    payload
}

pub fn build_api_messages(system_prompt: &str, messages: &[ChatMessage]) -> Vec<Value> {
    messages_to_api(system_prompt, messages)
}

fn snippet(body: &str) -> String {
    let t: String = body.chars().take(300).collect();
    t.replace('\n', " ")
}

fn http_error_message(status: u16, body: &str) -> String {
    let hint = match status {
        401 | 403 => " — check the API key in Settings",
        404 => " — check the base URL and model in Settings",
        400 if body.to_ascii_lowercase().contains("model") => " — is the configured model loaded?",
        503 | 502 | 500 => " — the backend may still be loading the model",
        _ => "",
    };
    format!("Backend error HTTP {status}{hint}: {}", snippet(body))
}

fn friendly_transport_error(err: &reqwest::Error, base_url: &str) -> String {
    if err.is_connect() || err.is_timeout() {
        format!(
            "Backend not reachable at {base_url}. Check the configured endpoint in Settings and retry."
        )
    } else {
        format!("Backend request failed: {err}")
    }
}

/// Convenience: parse accumulated tool calls from an object (used by tests / tool loop).
pub fn tool_calls_from_value(v: &Value) -> Vec<ToolCall> {
    let mut out = Vec::new();
    if let Some(arr) = v.as_array() {
        for item in arr {
            out.push(ToolCall {
                id: item.get("id").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
                kind: "function".into(),
                function: FunctionCall {
                    name: item["function"]["name"].as_str().unwrap_or_default().to_string(),
                    arguments: item["function"]["arguments"].as_str().unwrap_or_default().to_string(),
                },
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    fn chat_params() -> ChatParams {
        ChatParams {
            model: "m".into(),
            temperature: 0.2,
            max_tokens: 128,
            reasoning_param: "reasoning_effort".into(),
            reasoning_on_value: "low".into(),
            reasoning_off_value: String::new(),
            reasoning: false,
            tools: false,
            image_max_tokens: 0,
        }
    }

    /// Start a mock HTTP server answering one request per response in
    /// `responses`, each written as a sequence of raw byte chunks.
    fn mock_server(responses: Vec<Vec<Vec<u8>>>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for chunks in responses {
                let Ok((mut sock, _)) = listener.accept() else { return };
                let mut buf = [0u8; 8192];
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

    fn collect(provider: &Provider, payload: &Value) -> Vec<ProviderEvent> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut events = Vec::new();
        rt.block_on(async {
            provider.stream_chat(payload, |ev| events.push(ev)).await;
        });
        events
    }

    /// Apply events exactly as the app does: (content, reasoning, tool calls).
    fn assemble(events: &[ProviderEvent]) -> (String, String, Option<Vec<ToolCall>>) {
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tools = None;
        for ev in events {
            match ev {
                ProviderEvent::ContentDelta(t) => crate::stream::apply(&mut content, TextUpdate::Delta(t.clone())),
                ProviderEvent::ContentSnapshot(t) => crate::stream::apply(&mut content, TextUpdate::Snapshot(t.clone())),
                ProviderEvent::ReasoningDelta(t) => crate::stream::apply(&mut reasoning, TextUpdate::Delta(t.clone())),
                ProviderEvent::ReasoningSnapshot(t) => crate::stream::apply(&mut reasoning, TextUpdate::Snapshot(t.clone())),
                ProviderEvent::Finished { tool_calls, .. } => tools = Some(tool_calls.clone()),
                ProviderEvent::Error { .. } => {}
            }
        }
        (content, reasoning, tools)
    }

    fn payload() -> Value {
        json!({"model": "m", "stream": true, "messages": []})
    }

    fn delta(content: &str) -> String {
        json!({"choices": [{"delta": {"content": content}}]}).to_string()
    }

    fn reasoning_delta(text: &str) -> String {
        json!({"choices": [{"delta": {"reasoning_content": text}}]}).to_string()
    }

    fn feed(state: &mut StreamState, payloads: &[&str]) -> Vec<ProviderEvent> {
        let mut out = Vec::new();
        for p in payloads {
            out.extend(state.feed_payload(p));
        }
        out
    }

    // ------------------------------------------------------------ StreamState

    #[test]
    fn stream_state_handles_incremental_tokens() {
        let mut st = StreamState::new();
        let evs = feed(&mut st, &[&delta("Hel"), &delta("lo"), &delta(", world")]);
        assert_eq!(st.content(), "Hello, world");
        assert_eq!(assemble(&evs).0, "Hello, world");
        assert_eq!(
            evs,
            vec![
                ProviderEvent::ContentDelta("Hel".into()),
                ProviderEvent::ContentDelta("lo".into()),
                ProviderEvent::ContentDelta(", world".into()),
            ]
        );
    }

    #[test]
    fn stream_state_handles_cumulative_snapshots() {
        let mut st = StreamState::new();
        let evs = feed(&mut st, &[&delta("He"), &delta("Hello"), &delta("Hello world"), &delta("Hello world!")]);
        // Without snapshot handling this would be "HeHelloHello worldHello world!".
        assert_eq!(st.content(), "Hello world!");
        assert_eq!(assemble(&evs).0, "Hello world!");
        assert!(evs.contains(&ProviderEvent::ContentSnapshot("Hello".into())));
    }

    #[test]
    fn stream_state_replaces_when_snapshot_rewrites_text() {
        let mut st = StreamState::new();
        let evs = feed(&mut st, &[&delta("Hello"), &delta("Hello world"), &delta("Hello brave world")]);
        assert_eq!(st.content(), "Hello brave world");
        assert_eq!(assemble(&evs).0, "Hello brave world");
        assert_eq!(st.content(), "Hello brave world");
    }

    #[test]
    fn stream_state_separates_reasoning_and_answer() {
        let mut st = StreamState::new();
        let evs = feed(
            &mut st,
            &[&reasoning_delta("think "), &reasoning_delta("hard"), &delta("Answer"), &delta("!")],
        );
        assert_eq!(st.reasoning(), "think hard");
        assert_eq!(st.content(), "Answer!");
        let (content, reasoning, _) = assemble(&evs);
        assert_eq!((content.as_str(), reasoning.as_str()), ("Answer!", "think hard"));
    }

    #[test]
    fn stream_state_counts_duplicate_reasoning_fields_once() {
        let mut st = StreamState::new();
        let ev = json!({"choices": [{"delta": {"reasoning_content": "abc", "reasoning": "abc"}}]}).to_string();
        st.feed_payload(&ev);
        assert_eq!(st.reasoning(), "abc");
    }

    #[test]
    fn stream_state_keeps_tool_calls_out_of_content() {
        let mut st = StreamState::new();
        let evs = feed(
            &mut st,
            &[
                &delta("Let me check. "),
                &json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"pa"}}]}}]}).to_string(),
                &json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "th\": \"a.txt\"}"}}]}}]}).to_string(),
                &json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}).to_string(),
            ],
        );
        assert_eq!(st.content(), "Let me check. ");
        assert_eq!(st.finish_reason(), Some("tool_calls"));
        let (content, reasoning, _) = assemble(&evs);
        assert_eq!(content, "Let me check. ");
        assert!(reasoning.is_empty());
        let tools = st.tool_calls();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].id, "call_1");
        assert_eq!(tools[0].function.name, "read_file");
        assert_eq!(tools[0].function.arguments, "{\"path\": \"a.txt\"}");
    }

    #[test]
    fn stream_state_ignores_partial_json_and_handles_done() {
        let mut st = StreamState::new();
        let evs = feed(&mut st, &["{\"choices\": [{\"delta\"", "", "[DONE]", &delta("late")]);
        assert!(evs.is_empty());
        assert!(st.done);
        assert_eq!(st.content(), "");
    }

    #[test]
    fn stream_state_surfaces_backend_error() {
        let mut st = StreamState::new();
        let evs = feed(&mut st, &["{\"error\":{\"message\":\"model not loaded\"}}", &delta("ignored")]);
        assert!(evs.is_empty());
        assert_eq!(st.error.as_deref(), Some("model not loaded"));
        assert_eq!(st.content(), "");
    }

    #[test]
    fn stream_state_isolated_between_generations() {
        let mut a = StreamState::new();
        feed(&mut a, &[&delta("first answer")]);
        let mut b = StreamState::new();
        assert_eq!(b.content(), "");
        feed(&mut b, &[&delta("second")]);
        assert_eq!(b.content(), "second");
        assert_eq!(a.content(), "first answer");
    }

    #[test]
    fn stream_state_keeps_whitespace_markdown_latex_unicode() {
        let mut st = StreamState::new();
        let chunks = ["  # Title\n\n", "`code`  \n", "$x^2 + y^2 = z^2$\n", "héllo 😀 world"];
        let evs = feed(&mut st, &[&delta(chunks[0]), &delta(chunks[1]), &delta(chunks[2]), &delta(chunks[3])]);
        assert_eq!(st.content(), chunks.concat());
        assert_eq!(assemble(&evs).0, chunks.concat());
    }

    // --------------------------------------------------------------- transport

    #[test]
    fn rejects_non_local_endpoints() {
        assert!(Provider::new("https://api.example.com/v1", None).is_err());
        assert!(Provider::new("http://127.0.0.1:52625/v1", None).is_ok());
        assert!(Provider::new("http://localhost:52625/v1/", None).is_ok());
    }

    #[test]
    fn payload_has_expected_fields() {
        let p = ChatParams { reasoning: false, tools: false, ..chat_params() };
        let payload = build_payload(&p, vec![json!({"role": "user", "content": "hi"})], None);
        assert_eq!(payload["model"], "m");
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["max_tokens"], 128);
        assert!(payload.get("reasoning_effort").is_none());
        assert!(payload.get("tools").is_none());
    }

    #[test]
    fn payload_thinking_toggle_and_flm_fast_defaults() {
        let off = ChatParams {
            reasoning_param: "think".into(),
            reasoning_on_value: "true".into(),
            reasoning_off_value: "false".into(),
            reasoning: false,
            temperature: 0.0,
            ..chat_params()
        };
        let payload = build_payload(&off, vec![json!({"role": "user", "content": "hi"})], None);
        assert_eq!(payload["think"], json!(false));
        assert_eq!(payload["temperature"], json!(0.0));
        assert_eq!(payload["stream"], json!(true));
        assert_eq!(payload["stream_options"]["include_usage"], json!(true));
        for forbidden in ["presence_penalty", "repetition_penalty", "top_k", "min_p", "response_format", "top_p", "frequency_penalty"] {
            assert!(payload.get(forbidden).is_none(), "{forbidden} must stay unset on the greedy path");
        }
        let on = ChatParams { reasoning: true, temperature: 1.0, ..off.clone() };
        let payload = build_payload(&on, vec![json!({"role": "user", "content": "hi"})], None);
        assert_eq!(payload["think"], json!(true));
        assert_eq!(payload["temperature"], json!(1.0));
        assert!(payload.get("stream_options").is_some());
    }

    #[test]
    fn payload_reasoning_and_tools_optional() {
        let p = ChatParams { reasoning: true, reasoning_on_value: "high".into(), tools: true, ..chat_params() };
        let tools = crate::tools::specs();
        let payload = build_payload(&p, vec![], Some(&tools));
        assert_eq!(payload["reasoning_effort"], "high");
        assert_eq!(payload["tools"].as_array().unwrap().len(), crate::tools::specs().len());
        assert_eq!(payload["tool_choice"], "auto");
    }

    #[test]
    fn streams_text_and_reasoning_from_mock_server() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"more\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":4},\"active_kv_tokens\":9,\"prefill_duration_ttft\":0.25,\"decoding_duration\":0.5,\"prefill_speed_tps\":4.0,\"decoding_speed_tps\":4.0}}\n\n",
            "data: [DONE]\n\n",
        );
        let (url, server) = mock_server(vec![vec![sse_response(body)]]);
        let provider = Provider::new(&url, None).unwrap();
        let events = collect(&provider, &payload());
        server.join().unwrap();

        let (content, reasoning, _) = assemble(&events);
        assert_eq!(content, "Hello");
        assert_eq!(reasoning, "think more");
        let finished = events.iter().find_map(|e| match e {
            ProviderEvent::Finished { finish_reason, prompt_tokens, completion_tokens, usage, .. } => {
                Some((finish_reason.clone(), *prompt_tokens, *completion_tokens, usage.clone()))
            }
            _ => None,
        });
        assert_eq!(finished.as_ref().map(|f| (f.0.clone(), f.1, f.2)), Some((Some("stop".into()), Some(5), Some(2))));
        let usage = finished.unwrap().3.expect("usage metrics");
        assert_eq!(usage.cached_tokens, Some(4));
        assert_eq!(usage.active_kv_tokens, Some(9));
        assert_eq!(usage.prefill_duration_ttft, Some(0.25));
        assert_eq!(usage.decoding_duration, Some(0.5));
        assert_eq!(usage.decoding_speed_tps, Some(4.0));
        assert!(usage.log_line().contains("decoding_speed_tps=4.00"));
        assert!(usage.log_line().contains("prefill_duration_ttft=0.25"));
        assert!(usage.log_line().contains("cached_tokens=4"));
        assert!(usage.log_line().contains("active_kv_tokens=9"));
    }

    #[test]
    fn cumulative_snapshot_stream_over_http() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"The\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"The cat\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"The cat sat.\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (url, server) = mock_server(vec![vec![sse_response(body)]]);
        let provider = Provider::new(&url, None).unwrap();
        let events = collect(&provider, &payload());
        server.join().unwrap();
        assert_eq!(assemble(&events).0, "The cat sat.");
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ContentDelta(t) | ProviderEvent::ContentSnapshot(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("|");
        assert!(!text.contains("TheThe"));
    }

    #[test]
    fn rapid_token_generation_is_exact() {
        let mut body = String::new();
        let n = 3000;
        for i in 0..n {
            body.push_str(&format!("data: {}\n\n", delta(&format!("t{i} "))));
        }
        body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
        body.push_str("data: [DONE]\n\n");
        let (url, server) = mock_server(vec![vec![sse_response(&body)]]);
        let provider = Provider::new(&url, None).unwrap();
        let events = collect(&provider, &payload());
        server.join().unwrap();
        let expected: String = (0..n).map(|i| format!("t{i} ")).collect();
        assert_eq!(assemble(&events).0, expected);
        assert_eq!(events.iter().filter(|e| matches!(e, ProviderEvent::Finished { .. })).count(), 1);
        assert!(events.iter().all(|e| !matches!(e, ProviderEvent::Error { .. })));
    }

    #[test]
    fn fragmented_sse_and_utf8_boundaries() {
        let text = "héllo wörld 😀 fin";
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n",
            delta("héllo wörld "),
            delta("😀 fin"),
        );
        let full = sse_response(&body);
        // 7-byte fragments cut inside headers, JSON, and multi-byte UTF-8.
        let chunks: Vec<Vec<u8>> = full.chunks(7).map(|c| c.to_vec()).collect();
        let (url, server) = mock_server(vec![chunks]);
        let provider = Provider::new(&url, None).unwrap();
        let events = collect(&provider, &payload());
        server.join().unwrap();
        assert_eq!(assemble(&events).0, text);
    }

    #[test]
    fn consecutive_requests_do_not_inherit_text() {
        let b1 = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let b2 = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"second\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" reply\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (url, server) = mock_server(vec![vec![sse_response(b1)], vec![sse_response(b2)]]);
        let provider = Provider::new(&url, None).unwrap();
        let first = collect(&provider, &payload());
        let second = collect(&provider, &payload());
        server.join().unwrap();
        assert_eq!(assemble(&first).0, "first answer");
        assert_eq!(assemble(&second).0, "second reply");
    }

    #[test]
    fn stream_without_completion_marker_reports_error_and_keeps_partial() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" text\"}}]}\n\n",
        );
        let (url, server) = mock_server(vec![vec![sse_response(body)]]);
        let provider = Provider::new(&url, None).unwrap();
        let events = collect(&provider, &payload());
        server.join().unwrap();
        assert_eq!(assemble(&events).0, "partial text");
        assert!(events.iter().any(|e| matches!(e, ProviderEvent::Error { .. })));
        assert!(!events.iter().any(|e| matches!(e, ProviderEvent::Finished { .. })));
    }

    #[test]
    fn aborted_request_stops_without_duplication() {
        // Server sends the first event immediately and the rest only after a
        // delay; the client task is aborted after the first content event,
        // exactly like the Stop button does.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf);
            let first = "data: {\"choices\":[{\"delta\":{\"content\":\"one\"}}]}\n\n";
            let later = "data: {\"choices\":[{\"delta\":{\"content\":\" two\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                first.len(),
                first
            );
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.flush();
            std::thread::sleep(Duration::from_millis(300));
            let _ = sock.write_all(format!("{:x}\r\n{}\r\n0\r\n\r\n", later.len(), later).as_bytes());
            let _ = sock.flush();
        });
        let provider = Provider::new(&format!("http://{addr}/v1"), None).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut events = Vec::new();
        rt.block_on(async {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let p = provider.clone();
            let pl = payload();
            let task = tokio::spawn(async move {
                p.stream_chat(&pl, |ev| {
                    let _ = tx.send(ev);
                })
                .await;
            });
            while let Some(ev) = rx.recv().await {
                events.push(ev);
                if matches!(events.last(), Some(ProviderEvent::ContentDelta(_))) {
                    break;
                }
            }
            task.abort();
            tokio::time::sleep(Duration::from_millis(400)).await;
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        });
        let _ = server.join();
        let content = assemble(&events).0;
        assert_eq!(content, "one");
    }

    #[test]
    fn reports_http_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let body = "{\"error\":{\"message\":\"model not loaded\"}}";
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });
        let provider = Provider::new(&format!("http://{addr}/v1"), None).unwrap();
        let events = collect(&provider, &payload());
        assert!(matches!(&events[0], ProviderEvent::Error { message } if message.contains("503")));
    }

    #[test]
    fn reports_backend_error_object_in_stream() {
        let body = "data: {\"error\":{\"message\":\"context length exceeded\"}}\n\n";
        let (url, server) = mock_server(vec![vec![sse_response(body)]]);
        let provider = Provider::new(&url, None).unwrap();
        let events = collect(&provider, &payload());
        server.join().unwrap();
        assert_eq!(events, vec![ProviderEvent::Error { message: "context length exceeded".into() }]);
    }

    #[test]
    fn lists_models_from_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let body = "{\"data\":[{\"id\":\"nemotron-bolt\"},{\"id\":\"other\"}]}";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let provider = Provider::new(&format!("http://{addr}/v1"), None).unwrap();
        let models = rt.block_on(provider.list_models()).unwrap();
        assert_eq!(models, vec!["nemotron-bolt", "other"]);
    }
}
