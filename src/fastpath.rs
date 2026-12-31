//! Fast tool-call path: cached static request prefix, live local time
//! injection, turnaround instrumentation, and recovery of tool calls that the
//! model wrote as plain-text JSON.
//!
//! Measured turnaround (see `ToolTimings`) runs from "tool-call stream chunk
//! finished" to "next POST /v1/chat/completions written to FLM":
//! parse/validate -> execute -> rebuild & serialize payload -> HTTP send.
//! FLM prefill/decode and (for web tools) network waiting are separate.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::chat::{ChatMessage, FunctionCall, ToolCall, inject_live_time, messages_to_api};
use crate::provider::{ChatParams, Provider};

/// Immutable, reusable request skeleton: the static system prompt and tool
/// schemas are serialized once and kept in memory, so a follow-up request only
/// supplies the conversation and the live timestamp.
#[derive(Clone, Debug)]
pub struct RequestTemplate {
    system_prompt: String,
    tools: Option<Value>,
    base: Map<String, Value>,
    /// Pre-computed static prefix size (system prompt + tools + base fields)
    /// used to pre-size the serialization buffer once per template.
    static_bytes: usize,
}

impl RequestTemplate {
    pub fn new(params: &ChatParams, system_prompt: &str, tools: Option<&[Value]>) -> Self {
        let mut base = Map::new();
        base.insert("model".into(), json!(params.model));
        base.insert("stream".into(), json!(true));
        base.insert("stream_options".into(), json!({"include_usage": true}));
        base.insert("temperature".into(), json!(params.temperature));
        base.insert("max_tokens".into(), json!(params.max_tokens));
        if params.image_max_tokens > 0 {
            base.insert("image-max-tokens".into(), json!(params.image_max_tokens));
        }
        if !params.reasoning_param.trim().is_empty() {
            let val = if params.reasoning {
                params.reasoning_on_value.trim()
            } else {
                params.reasoning_off_value.trim()
            };
            if !val.is_empty() {
                let v = match val.parse::<f64>() {
                    Ok(n) if n.fract() == 0.0 => json!(n as i64),
                    Ok(n) => json!(n),
                    Err(_) if val.eq_ignore_ascii_case("true") => json!(true),
                    Err(_) if val.eq_ignore_ascii_case("false") => json!(false),
                    Err(_) => json!(val),
                };
                base.insert(params.reasoning_param.trim().to_string(), v);
            }
        }
        let tools_val = if params.tools {
            tools.filter(|t| !t.is_empty()).map(|t| Value::Array(t.to_vec()))
        } else {
            None
        };
        let system_prompt = system_prompt.trim_end().to_string();
        let static_bytes = system_prompt.len()
            + tools_val.as_ref().map(|t| t.to_string().len()).unwrap_or(0)
            + serde_json::to_string(&Value::Object(base.clone())).map(|b| b.len()).unwrap_or(256)
            + 512;
        Self {
            system_prompt,
            tools: tools_val,
            base,
            static_bytes,
        }
    }

    /// Pre-sized serialization capacity for one request: the static prefix plus
    /// a conservative estimate of the conversation and live timestamp.
    pub fn capacity_hint(&self, messages: &[ChatMessage], time_line: &str) -> usize {
        let mut body = time_line.len() + 128;
        for m in messages {
            body += m.content.len() + 64;
            for im in &m.images {
                body += im.data_b64.len() + 96;
            }
            for c in &m.tool_calls {
                body += c.function.name.len() + c.function.arguments.len() + 64;
            }
        }
        // Base64 images and tool schemas dominate; add generous slack so the
        // serializer never has to grow the buffer on the hot path.
        self.static_bytes + body * 2 + 2048
    }

    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    pub fn tools(&self) -> Option<&Value> {
        self.tools.as_ref()
    }

    /// Actual non-message request fields as they will be serialized (model,
    /// stream, stream_options, temperature, max_tokens, and the configured
    /// reasoning toggle when its value is non-empty), sorted by key. The
    /// `tool_choice` value is what `build_payload`/`build_bytes` will add.
    pub fn body_fields_summary(&self) -> String {
        let mut keys: Vec<&String> = self.base.keys().collect();
        keys.sort();
        let mut parts: Vec<String> = keys
            .iter()
            .map(|k| format!("{k}={}", self.base.get(*k).map(|v| v.to_string()).unwrap_or_default()))
            .collect();
        parts.push(format!(
            "tool_choice={}",
            if self.tools.is_some() { "auto" } else { "unset" }
        ));
        parts.join(" ")
    }

    /// Whether the outbound body carries the named reasoning/thinking field.
    pub fn has_reasoning_field(&self, param: &str) -> bool {
        !param.trim().is_empty() && self.base.contains_key(param.trim())
    }

    /// Build the chat-completions payload for one request. The static system
    /// prompt and tool schemas come first and are byte-identical across
    /// requests; the live local date/time is appended to the latest user
    /// message (after the static prefix), refreshed by the caller every time.
    pub fn build_payload(&self, messages: &[ChatMessage], time_line: &str) -> Value {
        let mut api = messages_to_api("", messages);
        if !self.system_prompt.trim().is_empty() {
            api.insert(0, json!({"role": "system", "content": self.system_prompt}));
        }
        inject_live_time(&mut api, time_line);
        let mut payload = Value::Object(self.base.clone());
        // The image token budget is only meaningful when the request actually
        // carries an image; omit it on text-only turns.
        if self.base.contains_key("image-max-tokens")
            && !messages.iter().any(|m| !m.images.is_empty())
        {
            payload.as_object_mut().expect("object").remove("image-max-tokens");
        }
        payload["messages"] = Value::Array(api);
        if let Some(tools) = &self.tools {
            payload["tools"] = tools.clone();
            payload["tool_choice"] = json!("auto");
        }
        payload
    }

    /// Serialize the request body once directly into a pre-sized buffer,
    /// ready to POST (no intermediate growth/reallocation on the hot path).
    pub fn build_bytes(&self, messages: &[ChatMessage], time_line: &str) -> Result<Vec<u8>, String> {
        let payload = self.build_payload(messages, time_line);
        let cap = self.capacity_hint(messages, time_line);
        let mut buf: Vec<u8> = Vec::with_capacity(cap);
        serde_json::to_writer(&mut buf, &payload).map_err(|e| format!("serialize request: {e}"))?;
        Ok(buf)
    }
}

/// Per-tool-call turnaround instrumentation. Everything is milliseconds.
/// `harness_ms = total_turnaround_ms - external_wait_ms`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ToolTimings {
    pub parse_dispatch_ms: f64,
    pub exec_ms: f64,
    pub external_wait_ms: f64,
    pub rebuild_serialize_ms: f64,
    pub http_send_ms: f64,
    pub total_turnaround_ms: f64,
    pub harness_ms: f64,
}

impl ToolTimings {
    /// Write one debug/trace line. Call after the POST is on the wire so the
    /// log write never sits inside the measured budget.
    pub fn log(&self, tool: &str) {
        crate::logging::info(&format!(
            "tool-turnaround tool={tool} parse_dispatch_ms={:.2} exec_ms={:.2} external_wait_ms={:.2} rebuild_serialize_ms={:.2} http_send_ms={:.2} total_turnaround_ms={:.2} harness_ms={:.2}",
            self.parse_dispatch_ms,
            self.exec_ms,
            self.external_wait_ms,
            self.rebuild_serialize_ms,
            self.http_send_ms,
            self.total_turnaround_ms,
            self.harness_ms
        ));
    }
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

pub type UrlOpener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// One measured tool turn against a real local provider client. Used by the
/// automated turnaround benchmarks and usable as a library helper.
pub struct FastPath {
    pub provider: Arc<Provider>,
    pub template: RequestTemplate,
    pub tool_ctx: crate::tools::ToolContext,
    pub config: crate::config::Config,
}

impl FastPath {
    /// Parse/validate args, execute the tool, append its result, rebuild and
    /// serialize the next payload (with a fresh live timestamp), and POST it.
    pub async fn execute_tool_and_post(
        &self,
        call: &ToolCall,
        history: &[ChatMessage],
    ) -> (Result<String, String>, Result<(), String>, ToolTimings) {
        let t0 = Instant::now();
        let name = call.function.name.clone();
        let raw_args = call.function.arguments.clone();

        // 1. parse + dispatch classification
        let t_parse = Instant::now();
        let parsed: Result<Value, String> = if raw_args.trim().is_empty() {
            Ok(json!({}))
        } else {
            serde_json::from_str::<Value>(&raw_args)
                .map_err(|e| format!("invalid arguments for {name}: {e}"))
        };
        let is_research = crate::research::is_research_tool(&name);
        let parse_dispatch_ms = ms(t_parse.elapsed());

        // 2. execute (external waits accumulate in research::net separately)
        let _ = crate::research::net::take_external_wait_us();
        let t_exec = Instant::now();
        let result = match parsed {
            Err(e) => Err(e),
            Ok(_) => {
                if is_research {
                    crate::research::execute(self.config.clone(), &name, &raw_args).await
                } else if name == "capture_screen" {
                    Err("capture_screen needs the screen, so the app runs it through the window".into())
                } else {
                    crate::tools::execute(&self.tool_ctx, &name, &raw_args)
                }
            }
        };
        let exec_ms = ms(t_exec.elapsed());
        let external_wait_ms = crate::research::net::take_external_wait_us() as f64 / 1000.0;

        // 3. rebuild + serialize the next request
        let t_rebuild = Instant::now();
        let mut next: Vec<ChatMessage> = history.to_vec();
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = vec![call.clone()];
        next.push(assistant);
        let content = match &result {
            Ok(text) => text.clone(),
            Err(e) => format!("Tool error: {e}"),
        };
        next.push(ChatMessage::tool(call.id.clone(), content));
        let line = crate::chat::local_time_line();
        let bytes = self.template.build_bytes(&next, &line);
        let rebuild_serialize_ms = ms(t_rebuild.elapsed());

        // 4. POST the follow-up. The budget ends when the body is handed to the
        // HTTP stack (the mock answers instantly, so headers follow directly).
        let send_result = match &bytes {
            Ok(body) => {
                let t_send = Instant::now();
                let sent = Arc::new(std::sync::OnceLock::new());
                let r = match self
                    .provider
                    .post_chat_bytes_timed(body.clone(), sent.clone())
                    .await
                {
                    // Read the tiny mock body so the pooled connection is reused.
                    Ok(resp) => {
                        let _ = resp.bytes().await;
                        Ok(())
                    }
                    Err(e) => Err(e),
                };
                let sent_at = sent.get().copied().unwrap_or_else(Instant::now);
                (r, ms(sent_at.duration_since(t_send)), sent_at)
            }
            Err(e) => (Err(e.clone()), 0.0, Instant::now()),
        };
        let (post_result, http_send_ms, end_at) = send_result;
        let total = ms(end_at.duration_since(t0));
        let timings = ToolTimings {
            parse_dispatch_ms,
            exec_ms,
            external_wait_ms,
            rebuild_serialize_ms,
            http_send_ms,
            total_turnaround_ms: total,
            harness_ms: (total - external_wait_ms).max(0.0),
        };
        (result, post_result, timings)
    }
}

/// Recover a tool call that the model emitted as plain-text JSON instead of a
/// structured `tool_calls` entry, e.g. `{"query": "park city weather"}`.
///
/// Only an exact, whole-message JSON object is accepted, and only when its keys
/// are parameters of an advertised tool and cover that tool's required keys.
/// Returns a `ToolCall` (arguments = the object) so the normal path runs.
pub fn recover_text_tool_call(content: &str, tools: &[Value]) -> Option<ToolCall> {
    let trimmed = content.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') || trimmed.len() > 4096 {
        return None;
    }
    let v: Value = serde_json::from_str(trimmed).ok()?;
    let obj = v.as_object()?;
    if obj.is_empty() {
        return None;
    }

    // Shape 1: {"name": "web_search", "arguments": {"query": "..."}}.
    let mut chosen: Option<(String, String)> = None;
    if let (Some(name), Some(args)) = (
        obj.get("name").and_then(|n| n.as_str()),
        obj.get("arguments"),
    ) {
        if let Some(args_obj) = args.as_object() {
            if spec_accepts(tools, name, args_obj) {
                chosen = Some((name.to_string(), args.to_string()));
            }
        } else if let Some(args_str) = args.as_str() {
            if let Ok(args_obj) = serde_json::from_str::<Value>(args_str) {
                if let Some(map) = args_obj.as_object() {
                    if spec_accepts(tools, name, map) {
                        chosen = Some((name.to_string(), args_str.to_string()));
                    }
                }
            }
        }
    }

    // Shape 2: the arguments object alone, e.g. {"query": "..."}.
    if chosen.is_none() {
        let mut best: Option<(usize, String)> = None;
        for spec in tools {
            let Some(f) = spec.get("function") else { continue };
            let Some(name) = f.get("name").and_then(|n| n.as_str()) else { continue };
            if !spec_accepts(tools, name, obj) {
                continue;
            }
            let required = f
                .get("parameters")
                .and_then(|p| p.get("required"))
                .and_then(|r| r.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            // On identical shapes the research tools win: {"query": ...} is how
            // a model writes a web search, and search_files also takes `query`.
            let research_bonus = if crate::research::is_research_tool(name) { 5 } else { 0 };
            let score = required * 10 + obj.len() * 2 + research_bonus;
            if best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                best = Some((score, name.to_string()));
            }
        }
        if let Some((_, name)) = best {
            chosen = Some((name, trimmed.to_string()));
        }
    }

    let (name, arguments) = chosen?;
    Some(ToolCall {
        id: format!("call_{}", crate::chat::new_id()),
        kind: "function".into(),
        function: FunctionCall { name, arguments },
    })
}

fn spec_accepts(tools: &[Value], name: &str, args: &serde_json::Map<String, Value>) -> bool {
    let Some(spec) = tools.iter().find(|s| {
        s.get("function")
            .and_then(|f| f.get("name"))
            .and_then(|n| n.as_str())
            == Some(name)
    }) else {
        return false;
    };
    let params = spec.get("function").and_then(|f| f.get("parameters"));
    let required: Vec<&str> = params
        .and_then(|p| p.get("required"))
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    if required.is_empty() || !required.iter().all(|r| args.contains_key(*r)) {
        return false;
    }
    if let Some(props) = params.and_then(|p| p.get("properties")).and_then(|p| p.as_object()) {
        return args.keys().all(|k| props.contains_key(k));
    }
    false
}

/// Unwrap one fenced code block that makes up the entire message, e.g.
/// ```` ```\ncapture_screen{}\n``` ````. Returns the input unchanged when it is
/// not a single whole-message fence.
fn unwrap_single_fence(s: &str) -> &str {
    let Some(rest) = s.strip_prefix("```") else { return s };
    let Some(nl) = rest.find('\n') else { return s };
    let inner = &rest[nl + 1..];
    let Some(body) = inner.strip_suffix("```") else { return s };
    body.trim()
}

/// Parse one plain-text tool call: `name{}` or `name{key:value,...}` where a
/// value is `<|"|>...<|"|>` (a quoted string token emitted by some local
/// backends), JSON (`"...", 3, {"a":1}, [..]`), or a nested loose object.
fn parse_plaintext_args(inner: &str) -> Option<serde_json::Map<String, Value>> {
    let inner = inner.trim();
    if inner.is_empty() {
        return Some(serde_json::Map::new());
    }
    if inner.starts_with('{') {
        // A JSON object supplied verbatim.
        return match serde_json::from_str::<Value>(inner) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        };
    }
    // Split top-level `key: value` items, respecting quoted tokens, JSON
    // strings, and nested braces/brackets.
    let items = split_top_level(inner, ',')?;
    let mut map = serde_json::Map::new();
    for item in items {
        let item = item.trim();
        if item.is_empty() {
            return None;
        }
        let parts = split_top_level(item, ':')?;
        if parts.len() != 2 {
            return None;
        }
        let key = parts[0].trim().trim_matches('"').trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.') {
            return None;
        }
        let value = parse_loose_value(parts[1].trim())?;
        if map.insert(key.to_string(), value).is_some() {
            return None;
        }
    }
    Some(map)
}

/// Split `s` on `sep` at nesting depth 0, skipping over `<|"|>`-quoted tokens
/// and JSON strings. Returns `None` for unbalanced input.
fn split_top_level(s: &str, sep: char) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_json_string = false;
    let mut escaped = false;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if s[i..].starts_with("<|\"|>") {
            let rest = &s[i + 5..];
            let end = rest.find("<|\"|>")?;
            cur.push_str(&s[i..i + 5 + end + 5]);
            i += 5 + end + 5;
            continue;
        }
        let c = s[i..].chars().next()?;
        let w = c.len_utf8();
        if in_json_string {
            cur.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_json_string = false;
            }
        } else {
            match c {
                '"' => {
                    in_json_string = true;
                    cur.push(c);
                }
                '{' | '[' => {
                    depth += 1;
                    cur.push(c);
                }
                '}' | ']' => {
                    depth -= 1;
                    if depth < 0 {
                        return None;
                    }
                    cur.push(c);
                }
                c if c == sep && depth == 0 => {
                    out.push(std::mem::take(&mut cur));
                }
                _ => cur.push(c),
            }
        }
        i += w;
    }
    if depth != 0 || in_json_string {
        return None;
    }
    out.push(cur);
    Some(out)
}

fn parse_loose_value(raw: &str) -> Option<Value> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("<|\"|>") {
        let inner = raw.strip_prefix("<|\"|>")?.strip_suffix("<|\"|>")?;
        // A quoted token must be the whole value; an unsplit `<|"|>` would
        // fail `strip_suffix` above.
        if inner.contains("<|\"|>") {
            return None;
        }
        return Some(Value::String(inner.to_string()));
    }
    if raw.starts_with('"') {
        return serde_json::from_str::<Value>(raw).ok();
    }
    if raw.starts_with('{') && raw.ends_with('}') {
        let inner = &raw[1..raw.len() - 1];
        if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(raw) {
            return Some(Value::Object(m));
        }
        return parse_plaintext_args(inner).map(Value::Object);
    }
    if raw.starts_with('[') && raw.ends_with(']') {
        // Arrays may contain quoted tokens: rewrite each to a JSON string and
        // split on top-level commas.
        let inner = raw[1..raw.len() - 1].trim();
        if inner.is_empty() {
            return Some(Value::Array(Vec::new()));
        }
        let items = split_top_level(inner, ',')?;
        let mut arr = Vec::new();
        for it in items {
            arr.push(parse_loose_value(it.trim())?);
        }
        return Some(Value::Array(arr));
    }
    serde_json::from_str::<Value>(raw).ok()
}

fn plaintext_args_allowed(spec: &Value, args: &serde_json::Map<String, Value>) -> bool {
    let params = spec.get("function").and_then(|f| f.get("parameters"));
    let required: Vec<&str> = params
        .and_then(|p| p.get("required"))
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    if !required.iter().all(|r| args.contains_key(*r)) {
        return false;
    }
    match params.and_then(|p| p.get("properties")).and_then(|p| p.as_object()) {
        Some(props) => args.keys().all(|k| props.contains_key(k)),
        None => args.is_empty(),
    }
}

/// Recover a tool call the model wrote as plain text instead of a structured
/// `tool_calls` entry, e.g. `capture_screen{}` or
/// `open_app{name:<|"|>target<|"|>}`.
///
/// Strict by construction: the entire message (optionally inside one fenced
/// block) must be exactly one `name{...}` call, the name must match an
/// advertised tool exactly, and the parsed arguments must be valid keys for
/// that tool (required keys present, no unknown keys). Normal prose that
/// merely mentions a tool name never matches.
pub fn recover_plaintext_tool_call(content: &str, tools: &[Value]) -> Option<ToolCall> {
    let trimmed = strip_trailing_markers(content);
    if trimmed.is_empty() || trimmed.chars().count() > 4096 {
        return None;
    }
    let body = strip_trailing_markers(unwrap_single_fence(trimmed));
    if let Some(call) = parse_brace_call(body, tools) {
        return Some(call);
    }
    if let Some(call) = parse_python_call(body, tools) {
        return Some(call);
    }
    // A call the model wrapped in inline code after a short answer, e.g.
    // "**123928** `calculator{expression: "147 * 839 + 291"}`". Only a call
    // that ends the message qualifies; prose around it still never runs.
    if let Some(inner) = trailing_inline_code_call(trimmed) {
        if let Some(call) = parse_brace_call(inner, tools) {
            return Some(call);
        }
        if let Some(call) = parse_python_call(inner, tools) {
            return Some(call);
        }
    }
    None
}

/// Strip trailing special turn markers a local chat template can emit after a
/// plaintext call (`<tool_call|>`, `<|tool_call|>`, `<|/tool_call|>`,
/// `<end_of_turn>`), plus surrounding whitespace.
fn strip_trailing_markers(s: &str) -> &str {
    let mut t = s.trim();
    loop {
        let mut cut = false;
        for m in ["<tool_call|>", "<|tool_call|>", "<|/tool_call|>", "</tool_call>", "<end_of_turn>"] {
            if let Some(rest) = t.strip_suffix(m) {
                t = rest.trim_end();
                cut = true;
            }
        }
        if !cut {
            break;
        }
    }
    t
}

/// The single backtick-quoted span that ends the message, if any.
fn trailing_inline_code_call(content: &str) -> Option<&str> {
    let t = content.trim_end();
    let without = t.strip_suffix('`')?;
    let start = without.rfind('`')?;
    let inner = without[start + 1..].trim();
    if inner.is_empty() || inner.contains('`') {
        return None;
    }
    Some(inner)
}

/// `name{...}` plaintext call over the whole body.
fn parse_brace_call(body: &str, tools: &[Value]) -> Option<ToolCall> {
    let body = body.trim();
    let name_end = body
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_alphanumeric() || *c == '_')
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    if name_end == 0 {
        return None;
    }
    let name = &body[..name_end];
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let rest = body[name_end..].trim_start();
    if !rest.starts_with('{') || !rest.ends_with('}') {
        return None;
    }
    // Braces must balance and the call must end exactly at the last `}` (no
    // trailing prose, no early close).
    let inner = &rest[1..rest.len() - 1];
    let mut depth = 0i32;
    let mut in_json_string = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < inner.len() {
        if inner[i..].starts_with("<|\"|>") {
            let tail = &inner[i + 5..];
            let end = tail.find("<|\"|>")?;
            i += 5 + end + 5;
            continue;
        }
        let c = inner[i..].chars().next()?;
        if in_json_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_json_string = false;
            }
        } else {
            match c {
                '"' => in_json_string = true,
                '{' | '[' => depth += 1,
                '}' | ']' => {
                    depth -= 1;
                    if depth < 0 {
                        return None;
                    }
                }
                _ => {}
            }
        }
        i += c.len_utf8();
    }
    if depth != 0 || in_json_string {
        return None;
    }
    let spec = tools.iter().find(|s| {
        s.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()) == Some(name)
    })?;
    let args = parse_plaintext_args(inner)?;
    if !plaintext_args_allowed(spec, &args) {
        return None;
    }
    Some(ToolCall {
        id: format!("call_{}", crate::chat::new_id()),
        kind: "function".into(),
        function: FunctionCall {
            name: name.to_string(),
            arguments: Value::Object(args).to_string(),
        },
    })
}

/// Python-style plaintext call over the whole body: `name(key=value, ...)` or
/// `name({...})`. Only a whole-message call qualifies.
fn parse_python_call(body: &str, tools: &[Value]) -> Option<ToolCall> {
    let body = body.trim();
    let open = body.find('(')?;
    if !body.ends_with(')') {
        return None;
    }
    let name = body[..open].trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let spec = tools.iter().find(|s| {
        s.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()) == Some(name)
    })?;
    let inner = body[open + 1..body.len() - 1].trim();
    let args = if inner.is_empty() {
        serde_json::Map::new()
    } else if inner.starts_with('{') {
        match serde_json::from_str::<Value>(inner) {
            Ok(Value::Object(m)) => m,
            _ => return None,
        }
    } else {
        let mut map = serde_json::Map::new();
        for item in split_top_level(inner, ',')? {
            let item = item.trim();
            if item.is_empty() {
                return None;
            }
            let parts = split_top_level(item, '=')?;
            if parts.len() != 2 {
                return None;
            }
            let key = parts[0].trim();
            if key.is_empty()
                || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
            {
                return None;
            }
            let value = parse_loose_value(parts[1].trim())?;
            if map.insert(key.to_string(), value).is_some() {
                return None;
            }
        }
        map
    };
    if !plaintext_args_allowed(spec, &args) {
        return None;
    }
    Some(ToolCall {
        id: format!("call_{}", crate::chat::new_id()),
        kind: "function".into(),
        function: FunctionCall {
            name: name.to_string(),
            arguments: Value::Object(args).to_string(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SearchMode;
    use crate::tools::ToolContext;

    fn fake_tools() -> Vec<Value> {
        let mut t = crate::tools::specs();
        t.extend(crate::research::specs());
        t
    }

    #[test]
    fn template_reports_actual_thinking_field_presence() {
        let params = |param: &str, on: &str, off: &str, reasoning: bool| ChatParams {
            model: "m".into(),
            temperature: 0.0,
            max_tokens: 640,
            reasoning_param: param.into(),
            reasoning_on_value: on.into(),
            reasoning_off_value: off.into(),
            reasoning,
            tools: false,
            image_max_tokens: 0,
        };
        let off = RequestTemplate::new(&params("think", "true", "false", false), "sys", None);
        assert!(off.has_reasoning_field("think"));
        assert!(off.body_fields_summary().contains("think=false"));
        assert!(off.body_fields_summary().contains("tool_choice=unset"));
        let missing = RequestTemplate::new(&params("reasoning_effort", "low", "", false), "sys", None);
        assert!(!missing.has_reasoning_field("think"));
        assert!(!missing.body_fields_summary().contains("think="));
        assert!(!missing.body_fields_summary().contains("reasoning_effort"));
        let legacy = RequestTemplate::new(&params("reasoning_effort", "low", "none", true), "sys", None);
        assert!(legacy.body_fields_summary().contains("reasoning_effort=\"low\""));
    }

    #[test]
    fn json_assembly_uses_a_presized_buffer_within_the_harness_budget() {
        let params = ChatParams {
            model: "mock-primary".into(),
            temperature: 0.0,
            max_tokens: 1024,
            reasoning_param: String::new(),
            reasoning_on_value: String::new(),
            reasoning_off_value: String::new(),
            reasoning: false,
            tools: true,
            image_max_tokens: 0,
        };
        let tools = fake_tools();
        let tpl = RequestTemplate::new(&params, "You are a test assistant.", Some(&tools));
        let messages = vec![
            ChatMessage::user("explain the truss problem step by step"),
            ChatMessage::assistant("Sure — first resolve the reaction at A."),
            ChatMessage::user("now the tension in cable AB"),
        ];
        let time_line = "Current date/time: 2026-12-28 07:00 UTC";
        let cap = tpl.capacity_hint(&messages, time_line);
        let out = tpl.build_bytes(&messages, time_line).unwrap();
        // Pre-sized: the buffer was allocated once and never had to grow.
        assert!(cap >= out.len(), "hint {cap} < serialized {}", out.len());
        let mut buf: Vec<u8> = Vec::with_capacity(cap);
        serde_json::to_writer(&mut buf, &tpl.build_payload(&messages, time_line)).unwrap();
        assert_eq!(buf.capacity(), cap, "pre-sized buffer must not reallocate");
        assert_eq!(buf.len(), out.len());
        // Harness budget: request JSON assembly < 80 us p50 / < 500 us ceiling.
        let start = Instant::now();
        let iters = 200;
        for _ in 0..iters {
            let _ = tpl.build_bytes(&messages, time_line).unwrap();
        }
        let per = start.elapsed() / iters;
        assert!(
            per.as_nanos() < crate::perf::JSON_ASSEMBLE_NS as u128,
            "assembly p50 {per:?} exceeds the {} ns ceiling",
            crate::perf::JSON_ASSEMBLE_NS
        );
    }

    #[test]
    fn gemma4_image_budget_is_sent_only_when_set() {
        let mut params = ChatParams {
            model: "nemotron3.5-bolt-dflash:e4b".into(),
            temperature: 0.0,
            max_tokens: 640,
            reasoning_param: "think".into(),
            reasoning_on_value: "true".into(),
            reasoning_off_value: "false".into(),
            reasoning: false,
            tools: false,
            image_max_tokens: 1120,
        };
        let t = RequestTemplate::new(&params, "sys", None);
        assert!(t.body_fields_summary().contains("image-max-tokens=1120"));
        // Text-only messages omit the image budget from the built payload...
        let text_only = t.build_payload(&[ChatMessage::user("hi")], "now");
        assert!(text_only.get("image-max-tokens").is_none());
        // ...while a request carrying an image keeps it.
        let img = crate::chat::ImageAttachment {
            mime: "image/png".into(),
            data_b64: "AAAA".into(),
            width: 4,
            height: 4,
            label: None,
        };
        let with_image = t.build_payload(&[ChatMessage::user("hi").with_images(vec![img])], "now");
        assert_eq!(with_image["image-max-tokens"], serde_json::json!(1120));
        params.image_max_tokens = 0;
        let t = RequestTemplate::new(&params, "sys", None);
        assert!(!t.body_fields_summary().contains("image-max-tokens"));
    }

    #[test]
    fn plaintext_web_search_call_with_json_string_argument_recovers() {
        // Nemotron on FLM wrote this exact line as chat text on a none-tier turn.
        let tools = fake_tools();
        let content = r#"web_search{query: "why do not all ai companies use npus for power efficiency"}"#;
        let c = recover_plaintext_tool_call(content, &tools).unwrap();
        assert_eq!(c.function.name, "web_search");
        let args: Value = serde_json::from_str(&c.function.arguments).unwrap();
        assert_eq!(args["query"], "why do not all ai companies use npus for power efficiency");
    }

    #[test]
    fn plaintext_tool_call_fallback_is_strict() {
        let tools = crate::tools::specs();
        // Empty-argument call (required list empty).
        let c = recover_plaintext_tool_call("capture_screen{}", &tools).unwrap();
        assert_eq!(c.function.name, "capture_screen");
        assert_eq!(c.function.arguments, "{}");
        assert!(c.id.starts_with("call_"), "{}", c.id);
        // Quoted-token string argument.
        let c = recover_plaintext_tool_call("open_app{name:<|\"|>glimmer<|\"|>}", &tools).unwrap();
        assert_eq!(c.function.name, "open_app");
        let args: Value = serde_json::from_str(&c.function.arguments).unwrap();
        assert_eq!(args["name"], "glimmer");
        // Multi-argument, commas inside quoted tokens, and an array value.
        let c = recover_plaintext_tool_call(
            "sympy{operation:<|\"|>solve<|\"|>, equations:[<|\"|>x+y=3<|\"|>, <|\"|>x-y=1<|\"|>], expression:<|\"|>sin(x), cos(x)<|\"|>}",
            &tools,
        )
        .unwrap();
        let args: Value = serde_json::from_str(&c.function.arguments).unwrap();
        assert_eq!(args["operation"], "solve");
        assert_eq!(args["equations"][0], "x+y=3");
        assert_eq!(args["equations"][1], "x-y=1");
        assert_eq!(args["expression"], "sin(x), cos(x)");
        // Nested loose object value.
        let c = recover_plaintext_tool_call(
            "sympy{operation:<|\"|>substitute<|\"|>, expression:<|\"|>x^2<|\"|>, substitutions:{x:<|\"|>2<|\"|>}}",
            &tools,
        )
        .unwrap();
        let args: Value = serde_json::from_str(&c.function.arguments).unwrap();
        assert_eq!(args["substitutions"]["x"], "2");
        // A whole-message fenced block is allowed.
        let c = recover_plaintext_tool_call("```\ncapture_screen{}\n```", &tools).unwrap();
        assert_eq!(c.function.name, "capture_screen");

        // Backtick-wrapped call after a short answer (still ends the message).
        let c = recover_plaintext_tool_call("**123928** `calculator{expression: \"147 * 839 + 291\"}`", &tools).unwrap();
        assert_eq!(c.function.name, "calculator");
        let args: Value = serde_json::from_str(&c.function.arguments).unwrap();
        assert_eq!(args["expression"], "147 * 839 + 291");
        // Python-style whole-message call.
        let c = recover_plaintext_tool_call("search_files(query=\"*.rs\", max_results=10)", &tools).unwrap();
        assert_eq!(c.function.name, "search_files");
        let args: Value = serde_json::from_str(&c.function.arguments).unwrap();
        assert_eq!(args["query"], "*.rs");
        // Python-style with a JSON object argument.
        let c = recover_plaintext_tool_call("calculator({\"expression\":\"39312 / 3\"})", &tools).unwrap();
        assert_eq!(c.function.name, "calculator");
        // Trailing special turn marker after the call.
        let c = recover_plaintext_tool_call("search_files{query:<|\"|>config.toml<|\"|>}<tool_call|>", &tools).unwrap();
        assert_eq!(c.function.name, "search_files");

        // Normal prose mentioning a tool name is never executed.
        for prose in [
            "I will use capture_screen to look at your screen.",
            "Use capture_screen{} to look at it.",
            "The capture_screen{} call would run now.",
            "capture_screen{} and then I will describe it.",
            "```\ncapture_screen{}\n```\nthanks",
            "First I thought about open_app{name:<|\"|>x<|\"|>} but changed my mind.",
            "capture_screen{} is the right tool.",
            "Use `capture_screen{}` to look at it.",
            "I ran calculator{expression: \"1+1\"} earlier.",
        ] {
            assert!(
                recover_plaintext_tool_call(prose, &tools).is_none(),
                "prose must not run: {prose}"
            );
        }
        // Exact tool name required, and arguments must fit the schema.
        assert!(recover_plaintext_tool_call("unknown_tool{}", &tools).is_none());
        assert!(recover_plaintext_tool_call("open_app{title:<|\"|>x<|\"|>}", &tools).is_none());
        assert!(recover_plaintext_tool_call("open_app{}", &tools).is_none());
        assert!(recover_plaintext_tool_call("capture_screen{x:1}", &tools).is_none());
        assert!(recover_plaintext_tool_call("open_app{name:<|\"|>unterminated}", &tools).is_none());
        assert!(recover_plaintext_tool_call("open_app{name:<|\"|>a<|\"|>, name:<|\"|>b<|\"|>}", &tools).is_none());
    }

    #[test]
    fn template_payload_matches_direct_builder() {
        let params = ChatParams {
            model: "m".into(),
            temperature: 0.2,
            max_tokens: 640,
            reasoning_param: "reasoning_effort".into(),
            reasoning_on_value: "low".into(),
            reasoning_off_value: String::new(),
            reasoning: true,
            tools: true,
            image_max_tokens: 0,
        };
        let tools = fake_tools();
        let prompt = crate::chat::build_system_prompt("Base prompt.", true, SearchMode::Automatic);
        let template = RequestTemplate::new(&params, &prompt, Some(&tools));
        let msgs = vec![ChatMessage::user("hello"), ChatMessage::assistant("hi"), ChatMessage::user("again")];
        let payload = template.build_payload(&msgs, "Current date/time: 2026-12-28 00:45 (Monday, UTC+00:00)");
        // Same shape as provider::build_payload + build_api_messages with time appended.
        let api = messages_to_api(&prompt, &msgs);
        let mut direct = crate::provider::build_payload(
            &params,
            api,
            Some(template.tools().unwrap().as_array().unwrap()),
        );
        let mut api2 = messages_to_api(&prompt, &msgs);
        inject_live_time(&mut api2, "Current date/time: 2026-12-28 00:45 (Monday, UTC+00:00)");
        direct["messages"] = Value::Array(api2);
        assert_eq!(payload, direct);
    }

    #[test]
    fn time_line_format_uses_offset_and_weekday() {
        use chrono::TimeZone;
        let utc = chrono::Utc.with_ymd_and_hms(2026, 12, 28, 0, 45, 0).unwrap();
        assert_eq!(
            crate::chat::live_time_line(&utc),
            "Current date/time: 2026-12-28 00:45 (Monday, UTC+00:00)"
        );
        let ist = chrono::FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap();
        let d = ist.with_ymd_and_hms(2026, 12, 28, 6, 15, 0).unwrap();
        assert_eq!(
            crate::chat::live_time_line(&d),
            "Current date/time: 2026-12-28 06:15 (Monday, UTC+05:30)"
        );
        let est = chrono::FixedOffset::west_opt(5 * 3600).unwrap();
        let d = est.with_ymd_and_hms(2026, 12, 27, 19, 45, 0).unwrap();
        assert_eq!(
            crate::chat::live_time_line(&d),
            "Current date/time: 2026-12-27 19:45 (Sunday, UTC-05:00)"
        );
    }

    #[test]
    fn every_path_gets_live_time_and_static_prefix_stays_identical() {
        let params = ChatParams {
            model: "m".into(),
            temperature: 0.2,
            max_tokens: 640,
            reasoning_param: String::new(),
            reasoning_on_value: String::new(),
            reasoning_off_value: String::new(),
            reasoning: false,
            tools: true,
            image_max_tokens: 0,
        };
        let tools = fake_tools();
        let prompt = crate::chat::build_system_prompt("Base prompt.", true, SearchMode::Research);
        let template = RequestTemplate::new(&params, &prompt, Some(&tools));

        // Chat path: one user message.
        let chat_msgs = vec![ChatMessage::user("what is the news today?")];
        let chat_line = "Current date/time: 2026-12-28 00:45 (Monday, UTC+00:00)";
        let later_line = "Current date/time: 2026-12-28 00:46 (Monday, UTC+00:00)";
        let p1 = template.build_payload(&chat_msgs, chat_line);
        // Retry path: same conversation rebuilt a minute later.
        let p_retry = template.build_payload(&chat_msgs, later_line);
        // Screenshot path: user message with an image part.
        let img = crate::chat::ImageAttachment {
            mime: "image/jpeg".into(),
            data_b64: "AAAA".into(),
            width: 10,
            height: 10,
            label: None,
        };
        let shot_msgs = vec![ChatMessage::user("what's this error?").with_images(vec![img])];
        let p_shot = template.build_payload(&shot_msgs, later_line);
        // Tool follow-up: assistant tool call + tool result after the user message.
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls.push(ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "calculator".into(), arguments: "{\"expression\":\"2+2\"}".into() },
        });
        let follow_msgs = vec![
            ChatMessage::user("what is 2+2?"),
            assistant,
            ChatMessage::tool("c1", "2+2 = 4"),
        ];
        let p_follow = template.build_payload(&follow_msgs, later_line);

        let system_text = template.system_prompt().to_string();
        for (label, p, line) in [
            ("chat", &p1, chat_line),
            ("retry", &p_retry, later_line),
            ("screenshot", &p_shot, later_line),
            ("follow", &p_follow, later_line),
        ] {
            // Static prefix: identical system message text and identical tools.
            assert_eq!(p["messages"][0]["role"], "system", "{label}");
            assert_eq!(p["messages"][0]["content"].as_str().unwrap(), system_text, "{label}");
            assert_eq!(p["tools"], Value::Array(tools.clone()), "{label} prefix tools changed");
            // Live timestamp present, exact format, on every path.
            let dump = p["messages"].to_string();
            assert!(dump.contains(line), "{label}: {dump}");
        }
        // Every path has the same static prefix bytes (prefix cache safe).
        let prefix_len = system_text.len();
        for p in [&p1, &p_retry, &p_shot, &p_follow] {
            assert_eq!(p["messages"][0]["content"].as_str().unwrap().len(), prefix_len);
            assert!(p.get("stream_options").is_some());
        }
        // Retry rebuilt later carries the refreshed minute, not the old one.
        let chat_dump = p1["messages"].to_string();
        assert!(chat_dump.contains("00:45"));
        assert!(!chat_dump.contains("00:46"));
        // Tool follow-up keeps the timestamp on the latest user message (before
        // the assistant call / tool result), not appended to the tool message.
        let follow_users: Vec<&Value> = p_follow["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").collect();
        assert!(follow_users[0]["content"].as_str().unwrap().contains("Current date/time"));
        let tool_msg = p_follow["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(tool_msg["role"], "tool");
        assert!(!tool_msg["content"].as_str().unwrap().contains("Current date/time"));
        // Screenshot message keeps its text+image parts and gains a final text part.
        let parts = p_shot["messages"][1]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[2]["type"], "text");
        assert!(parts[2]["text"].as_str().unwrap().starts_with("Current date/time:"));
        // Stored messages were not mutated by injection.
        assert_eq!(chat_msgs[0].content, "what is the news today?");
    }

    #[test]
    fn recovers_plain_text_json_tool_calls() {
        let tools = fake_tools();
        let call = recover_text_tool_call(r#"{"query":"park city weather today"}"#, &tools).unwrap();
        assert_eq!(call.function.name, "web_search");
        assert_eq!(call.function.arguments, r#"{"query":"park city weather today"}"#);
        let wrapped = recover_text_tool_call(r#"{"name":"calculator","arguments":{"expression":"2+2"}}"#, &tools).unwrap();
        assert_eq!(wrapped.function.name, "calculator");
        assert_eq!(wrapped.function.arguments, r#"{"expression":"2+2"}"#);
        // Not JSON, extra keys, unknown tools and partial answers stay text.
        assert!(recover_text_tool_call("The answer is 42", &tools).is_none());
        assert!(recover_text_tool_call(r#"{"query":"x","bogus":1}"#, &tools).is_none());
        assert!(recover_text_tool_call(r#"{"nope":"x"}"#, &tools).is_none());
        assert!(recover_text_tool_call(r#"{"query":"x"} trailing"#, &tools).is_none());
        // Without research tools, {"query": ...} falls to the local file search.
        assert_eq!(
            recover_text_tool_call(r#"{"query":"x"}"#, &crate::tools::specs()).unwrap().function.name,
            "search_files"
        );
    }

    // ---------------------------------------------------------------- benchmarks

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Minimal keep-alive HTTP/1.1 mock server (FLM or SearXNG). Records accepted
    /// connections and requests; responds immediately so RTT stays on loopback.
    struct MockServer {
        addr: String,
        connections: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    }

    impl MockServer {
        fn start(body: &'static str, content_type: &'static str) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            listener.set_nonblocking(true).unwrap();
            let connections = Arc::new(AtomicUsize::new(0));
            let requests = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (c2, r2, s2) = (connections.clone(), requests.clone(), stop.clone());
            std::thread::spawn(move || {
                while !s2.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            c2.fetch_add(1, Ordering::Relaxed);
                            let r3 = r2.clone();
                            std::thread::spawn(move || handle_http_conn(stream, body, content_type, r3));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self { addr, connections, requests, stop }
        }

        fn base_url(&self) -> String {
            format!("http://{}/v1", self.addr)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = std::net::TcpStream::connect(&self.addr);
        }
    }

    fn handle_http_conn(
        mut stream: std::net::TcpStream,
        body: &'static str,
        content_type: &'static str,
        requests: Arc<AtomicUsize>,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        stream.set_nodelay(true).ok();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line.trim().is_empty() {
                continue;
            }
            let mut content_length = 0usize;
            let mut chunked = false;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 {
                    return;
                }
                if h == "\r\n" || h == "\n" {
                    break;
                }
                let lower = h.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
                    chunked = true;
                }
            }
            if chunked {
                // Read chunked request body until the zero-length terminator.
                loop {
                    let mut size_line = String::new();
                    if reader.read_line(&mut size_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
                    let mut chunk = vec![0u8; size];
                    if size > 0 && reader.read_exact(&mut chunk).is_err() {
                        return;
                    }
                    let mut crlf = String::new();
                    let _ = reader.read_line(&mut crlf);
                    if size == 0 {
                        break;
                    }
                }
            } else {
                let mut buf = vec![0u8; content_length];
                if reader.read_exact(&mut buf).is_err() {
                    return;
                }
            }
            requests.fetch_add(1, Ordering::Relaxed);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).is_err() || stream.write_all(body.as_bytes()).is_err() {
                return;
            }
            let _ = stream.flush();
        }
    }

    fn percentiles(mut samples: Vec<f64>) -> (f64, f64, f64, f64) {
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let at = |p: f64| -> f64 {
            if samples.is_empty() {
                return 0.0;
            }
            let idx = ((samples.len() as f64) * p).ceil() as usize;
            samples[idx.saturating_sub(1).min(samples.len() - 1)]
        };
        (at(0.50), at(0.95), at(0.99), *samples.last().unwrap_or(&0.0))
    }

    const FLM_BODY: &str = r#"{"id":"mock","choices":[]}"#;
    const SEARX_BODY: &str = r#"{"results":[{"title":"Park City weather","url":"https://weather.example/park-city","content":"Sunny, 31F, 5 mph wind.","engine":"mock"}]}"#;

    fn make_fastpath(flm: &MockServer, config: crate::config::Config, ctx: ToolContext) -> FastPath {
        let provider = Arc::new(Provider::new(&flm.base_url(), None).unwrap());
        let params = ChatParams {
            model: "mock-model".into(),
            temperature: 0.2,
            max_tokens: 640,
            reasoning_param: "reasoning_effort".into(),
            reasoning_on_value: "low".into(),
            reasoning_off_value: String::new(),
            reasoning: false,
            tools: true,
            image_max_tokens: 0,
        };
        let tools = fake_tools();
        let prompt = crate::chat::build_system_prompt("You are Saccade.", true, SearchMode::Automatic);
        let template = RequestTemplate::new(&params, &prompt, Some(&tools));
        FastPath { provider, template, tool_ctx: ctx, config }
    }

    fn tool_call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: format!("call_{}", crate::chat::new_id()),
            kind: "function".into(),
            function: FunctionCall { name: name.into(), arguments: arguments.into() },
        }
    }

    fn report(case: &str, samples: &[f64]) -> (f64, f64, f64, f64) {
        let pct = percentiles(samples.to_vec());
        println!(
            "turnaround {case}: n={} p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
            samples.len(), pct.0, pct.1, pct.2, pct.3
        );
        pct
    }

    #[test]
    fn tool_turnaround_budget_with_mock_server() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let flm = MockServer::start(FLM_BODY, "application/json");
            let search = MockServer::start(SEARX_BODY, "application/json");
            let mut rcfg = crate::config::Config::default();
            rcfg.research.mode = SearchMode::Automatic;
            rcfg.research.searxng_url = format!("http://{}/", search.addr);
            rcfg.research.min_interval_ms = 0; // no artificial spacing in the benchmark
            crate::research::net::clear_response_cache();
            let mut tctx = ToolContext::new(std::env::temp_dir().join("saccade-fastpath-notes"));
            tctx.open_url = Some(Arc::new(|url: &str| {
                if url.starts_with("https://") { Ok(()) } else { Err("not http(s)".into()) }
            }));
            let fp = make_fastpath(&flm, rcfg, tctx);
            // Warm the localhost FLM connection (GET /models) and keep it pooled.
            fp.provider.warm().await;
            let history = vec![ChatMessage::user("benchmark question")];
            let n = 40usize;

            // calculator
            let exprs = ["2+2", "1/3 + 1/6", "sqrt(-4)", "2^100", "sin(pi/6)", "12.5 * 4 / 2"];
            let mut totals = Vec::new();
            for i in 0..n {
                let call = tool_call("calculator", &format!("{{\"expression\":\"{}\"}}", exprs[i % exprs.len()]));
                let (res, post, t) = fp.execute_tool_and_post(&call, &history).await;
                assert!(res.is_ok(), "calculator failed: {res:?}");
                assert!(post.is_ok(), "mock POST failed: {post:?}");
                assert!(t.total_turnaround_ms >= 0.0);
                totals.push(t.total_turnaround_ms);
            }
            let (_, p95, _, _) = report("calculator", &totals);
            assert!(p95 < 20.0, "calculator p95 {p95:.2} ms >= 20 ms");

            // symbolic math (pure Rust)
            let math_cases = [
                "{\"operation\":\"differentiate\",\"expression\":\"3*x^2 + 2*x\",\"variable\":\"x\"}",
                "{\"operation\":\"expand\",\"expression\":\"(x+1)^3\"}",
                "{\"operation\":\"solve\",\"expression\":\"x^2 - 5*x + 6 = 0\",\"variable\":\"x\"}",
                "{\"operation\":\"integrate\",\"expression\":\"2*x^2 + 3\",\"variable\":\"x\"}",
                "{\"operation\":\"substitute\",\"expression\":\"x^2 + 1\",\"variable\":\"x\",\"value\":\"3\"}",
            ];
            let mut totals = Vec::new();
            for i in 0..n {
                let call = tool_call("math", math_cases[i % math_cases.len()]);
                let (res, post, t) = fp.execute_tool_and_post(&call, &history).await;
                assert!(res.is_ok(), "math failed: {res:?}");
                assert!(post.is_ok());
                totals.push(t.total_turnaround_ms);
            }
            let (_, p95, _, _) = report("math(symbolic)", &totals);
            assert!(p95 < 20.0, "math p95 {p95:.2} ms >= 20 ms");

            // linalg
            let mat_cases = [
                "{\"operation\":\"matrix\",\"matrix_op\":\"det\",\"matrix\":\"[[1,2],[3,4]]\"}",
                "{\"operation\":\"matrix\",\"matrix_op\":\"inverse\",\"matrix\":\"[[2,1],[1,3]]\"}",
                "{\"operation\":\"matrix\",\"matrix_op\":\"rref\",\"matrix\":\"[[1,2,3],[2,4,7]]\"}",
                "{\"operation\":\"matrix\",\"matrix_op\":\"linsolve\",\"matrix\":\"[[2,1],[1,-1]]\",\"matrix_b\":\"[5,1]\"}",
            ];
            let mut totals = Vec::new();
            for i in 0..n {
                let call = tool_call("math", mat_cases[i % mat_cases.len()]);
                let (res, post, t) = fp.execute_tool_and_post(&call, &history).await;
                assert!(res.is_ok(), "linalg failed: {res:?}");
                assert!(post.is_ok());
                totals.push(t.total_turnaround_ms);
            }
            let (_, p95, _, _) = report("linalg", &totals);
            assert!(p95 < 20.0, "linalg p95 {p95:.2} ms >= 20 ms");

            // mocked open_url (hook returns immediately, browser not launched)
            let mut totals = Vec::new();
            for i in 0..n {
                let call = tool_call("open_url", &format!("{{\"url\":\"https://example.com/page/{i}\"}}"));
                let (res, post, t) = fp.execute_tool_and_post(&call, &history).await;
                assert!(res.is_ok(), "open_url failed: {res:?}");
                assert!(post.is_ok());
                totals.push(t.total_turnaround_ms);
            }
            let (_, p95, _, _) = report("open_url(mocked)", &totals);
            assert!(p95 < 20.0, "open_url p95 {p95:.2} ms >= 20 ms");

            // cached web search: first call populates the TTL cache, later calls hit it
            let query = "{\"query\":\"capital of australia\"}";
            let call = tool_call("web_search", query);
            let (res, post, _) = fp.execute_tool_and_post(&call, &history).await;
            assert!(res.is_ok(), "first web_search failed: {res:?}");
            assert!(post.is_ok());
            let hits_after_first = search.requests.load(Ordering::Relaxed);
            assert!(hits_after_first >= 1, "mock SearXNG was never called");
            let mut totals = Vec::new();
            for _ in 0..n {
                let call = tool_call("web_search", query);
                let (res, post, t) = fp.execute_tool_and_post(&call, &history).await;
                assert!(res.is_ok(), "cached web_search failed: {res:?}");
                assert!(post.is_ok());
                assert_eq!(t.external_wait_ms, 0.0, "cache hit should not wait on the network");
                totals.push(t.total_turnaround_ms);
            }
            let (_, p95, _, _) = report("web_search(cached)", &totals);
            assert!(p95 < 20.0, "cached web_search p95 {p95:.2} ms >= 20 ms");
            assert_eq!(search.requests.load(Ordering::Relaxed), hits_after_first, "cache hit re-fetched the server");

            // uncached live web search: harness_ms excludes the mock RTT (external wait)
            let mut harness = Vec::new();
            let mut totals = Vec::new();
            for i in 0..25 {
                let call = tool_call("web_search", &format!("{{\"query\":\"fresh query number {i}\"}}"));
                let (res, post, t) = fp.execute_tool_and_post(&call, &history).await;
                assert!(res.is_ok(), "live web_search failed: {res:?}");
                assert!(post.is_ok());
                harness.push(t.harness_ms);
                totals.push(t.total_turnaround_ms);
                // The mock RTT is external wait, not harness overhead.
                assert!(t.external_wait_ms > 0.0, "expected external wait on an uncached fetch");
            }
            let (h50, h95, h99, hmax) = percentiles(harness.clone());
            let (t50, t95, t99, tmax) = percentiles(totals.clone());
            println!(
                "turnaround web_search(uncached): n={} total p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms; harness p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
                harness.len(), t50, t95, t99, tmax, h50, h95, h99, hmax
            );
            assert!(h95 < 20.0, "uncached web_search harness p95 {h95:.2} ms >= 20 ms");
            println!("turnaround web_search(uncached) target<5ms harness p95={h95:.2}ms {}", if h95 < 5.0 { "MET" } else { "not met" });

            // keep-alive: the FLM client must not open one connection per request
            let flm_conns = flm.connections.load(Ordering::Relaxed);
            let flm_reqs = flm.requests.load(Ordering::Relaxed);
            println!("FLM mock: {flm_reqs} requests over {flm_conns} connections");
            assert!(flm_reqs >= 100);
            assert!(flm_conns <= 4, "expected pooled keep-alive connections, got {flm_conns} for {flm_reqs} requests");

            // warm sympy worker (only when a SymPy-capable Python is available)
            let py = std::env::var("SACCADE_TEST_PYTHON").unwrap_or_default();
            let py = if py.trim().is_empty() {
                ["python3", "python"]
                    .iter()
                    .find(|p| {
                        std::process::Command::new(p)
                            .args(["-c", "import sympy"])
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false)
                    })
                    .map(|s| s.to_string())
                    .unwrap_or_default()
            } else {
                py
            };
            if py.is_empty() {
                eprintln!("skipping warm sympy benchmark: no Python with sympy (set SACCADE_TEST_PYTHON)");
                return;
            }
            let mut sctx = ToolContext::new(std::env::temp_dir().join("saccade-fastpath-notes"));
            sctx.python_path = py;
            let sfp = make_fastpath(&flm, fp.config.clone(), sctx);
            // First call spawns the persistent worker (and extracts nothing here): not measured.
            let first = tool_call("sympy", "{\"operation\":\"differentiate\",\"expression\":\"x**3\",\"variable\":\"x\"}");
            let (res, post, _) = sfp.execute_tool_and_post(&first, &history).await;
            assert!(res.is_ok(), "sympy warm-up failed: {res:?}");
            assert!(post.is_ok());
            let sym_cases = [
                "{\"operation\":\"differentiate\",\"expression\":\"x**3 + 2*x\",\"variable\":\"x\"}",
                "{\"operation\":\"integrate\",\"expression\":\"2*x\",\"variable\":\"x\"}",
                "{\"operation\":\"integrate\",\"expression\":\"cos(x)\",\"variable\":\"x\",\"lower\":\"0\",\"upper\":\"pi/2\"}",
                "{\"operation\":\"solve\",\"expression\":\"x**2 - 4 = 0\",\"variable\":\"x\"}",
                "{\"operation\":\"matrix\",\"matrix\":\"[[1,2],[3,4]]\",\"matrix_op\":\"det\"}",
                "{\"operation\":\"simplify\",\"expression\":\"sin(x)**2 + cos(x)**2\"}",
            ];
            let mut totals = Vec::new();
            for i in 0..25 {
                let call = tool_call("sympy", sym_cases[i % sym_cases.len()]);
                let (res, post, t) = sfp.execute_tool_and_post(&call, &history).await;
                assert!(res.is_ok(), "warm sympy failed: {res:?}");
                assert!(post.is_ok());
                totals.push(t.total_turnaround_ms);
            }
            let (p50, p95, _, _) = report("sympy(warm worker)", &totals);
            println!("turnaround sympy warm p50={p50:.2}ms p95={p95:.2}ms");
            crate::tools::sympy::shutdown_worker();
            assert!(p95 < 20.0, "warm sympy p95 {p95:.2} ms >= 20 ms");
        });
    }
}
