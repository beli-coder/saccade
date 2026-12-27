//! OpenAI-compatible local inference client (streaming chat completions, model discovery).
//!
//! Scope is local-only by design: the URL must point at the loopback interface.

use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::chat::{ChatMessage, FunctionCall, ToolCall, messages_to_api};
use crate::config::is_local_endpoint;
use crate::sse::SseDecoder;

#[derive(Clone, Debug)]
pub struct ChatParams {
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
    /// Optional API field name for the reasoning toggle (empty = send nothing).
    pub reasoning_param: String,
    pub reasoning_on_value: String,
    pub reasoning: bool,
    /// Whether to advertise tools.
    pub tools: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    Delta { content: String, reasoning: String },
    Finished {
        finish_reason: Option<String>,
        tool_calls: Vec<ToolCall>,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
    },
    Error { message: String },
}

#[derive(Clone)]
pub struct Provider {
    client: reqwest::Client,
    base_url: String,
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
            .no_proxy()
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        Ok(Self {
            client,
            base_url: trimmed,
            api_key,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) if !key.trim().is_empty() => req.bearer_auth(key.trim()),
            _ => req,
        }
    }

    /// GET /models. Returns model identifiers in server order.
    pub async fn list_models(&self) -> Result<Vec<String>, String> {
        let url = format!("{}/models", self.base_url);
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

    /// POST /chat/completions with `stream: true`; emits deltas then a final event.
    pub async fn stream_chat<F>(&self, payload: &Value, mut emit: F)
    where
        F: FnMut(ProviderEvent) + Send,
    {
        let url = format!("{}/chat/completions", self.base_url);
        let resp = match self
            .auth(self.client.post(&url).json(payload))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                emit(ProviderEvent::Error {
                    message: friendly_transport_error(&e, &self.base_url),
                });
                return;
            }
        };
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            emit(ProviderEvent::Error {
                message: http_error_message(status.as_u16(), &body),
            });
            return;
        }

        let mut stream = resp.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut finish_reason: Option<String> = None;
        let mut prompt_tokens = None;
        let mut completion_tokens = None;
        let mut saw_done = false;
        let mut stream_error: Option<String> = None;

        'outer: while let Some(chunk) = stream.next().await {
            let bytes = match chunk {
                Ok(b) => b,
                Err(e) => {
                    stream_error = Some(friendly_transport_error(&e, &self.base_url));
                    break;
                }
            };
            for payload in decoder.feed(&bytes) {
                if payload.trim() == "[DONE]" {
                    saw_done = true;
                    break 'outer;
                }
                let Ok(v) = serde_json::from_str::<Value>(&payload) else {
                    continue;
                };
                if let Some(err) = v.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or_else(|| "backend reported an error");
                    stream_error = Some(msg.to_string());
                    break 'outer;
                }
                if let Some(usage) = v.get("usage") {
                    prompt_tokens = usage.get("prompt_tokens").and_then(|x| x.as_u64());
                    completion_tokens = usage.get("completion_tokens").and_then(|x| x.as_u64());
                }
                let Some(choice) = v.get("choices").and_then(|c| c.as_array()).and_then(|c| c.first()) else {
                    continue;
                };
                if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
                    finish_reason = Some(fr.to_string());
                }
                let Some(delta) = choice.get("delta") else {
                    continue;
                };
                let mut got_content = false;
                if let Some(t) = delta.get("content").and_then(|c| c.as_str()) {
                    if !t.is_empty() {
                        content.push_str(t);
                        got_content = true;
                    }
                }
                let mut got_reasoning = false;
                for key in ["reasoning_content", "reasoning"] {
                    if let Some(t) = delta.get(key).and_then(|c| c.as_str()) {
                        if !t.is_empty() {
                            reasoning.push_str(t);
                            got_reasoning = true;
                        }
                    }
                }
                if got_content || got_reasoning {
                    emit(ProviderEvent::Delta { content: content.clone(), reasoning: reasoning.clone() });
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|c| c.as_array()) {
                    for (pos, tc) in tcs.iter().enumerate() {
                        let index = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(pos as u64) as usize;
                        while tool_calls.len() <= index {
                            tool_calls.push(ToolCall::default());
                        }
                        let slot = &mut tool_calls[index];
                        if let Some(id) = tc.get("id").and_then(|i| i.as_str()) {
                            slot.id = id.to_string();
                        }
                        if let Some(t) = tc.get("type").and_then(|t| t.as_str()) {
                            slot.kind = t.to_string();
                        }
                        if let Some(func) = tc.get("function") {
                            if let Some(n) = func.get("name").and_then(|n| n.as_str()) {
                                slot.function.name.push_str(n);
                            }
                            if let Some(a) = func.get("arguments").and_then(|a| a.as_str()) {
                                slot.function.arguments.push_str(a);
                            }
                        }
                    }
                }
            }
        }
        if !saw_done && finish_reason.is_none() && stream_error.is_none() {
            for payload in decoder.finish() {
                if payload.trim() == "[DONE]" {
                    saw_done = true;
                    break;
                }
            }
            if !saw_done {
                stream_error =
                    Some("The response stream ended unexpectedly. Press Retry to continue.".into());
            }
        }
        if let Some(message) = stream_error {
            // Keep partial content visible; the UI shows the error banner plus Retry.
            emit(ProviderEvent::Error { message });
            return;
        }
        for tc in &mut tool_calls {
            if tc.id.is_empty() {
                tc.id = format!("call_{}", crate::chat::new_id());
            }
            if tc.kind.is_empty() {
                tc.kind = "function".into();
            }
        }
        emit(ProviderEvent::Finished {
            finish_reason,
            tool_calls,
            prompt_tokens,
            completion_tokens,
        });
    }
}

pub fn build_payload(params: &ChatParams, api_messages: Vec<Value>, tools: Option<&[Value]>) -> Value {
    let mut payload = json!({
        "model": params.model,
        "messages": api_messages,
        "stream": true,
        "temperature": params.temperature,
        "max_tokens": params.max_tokens,
    });
    if params.reasoning
        && !params.reasoning_param.trim().is_empty()
        && !params.reasoning_on_value.trim().is_empty()
    {
        let val = params.reasoning_on_value.trim();
        // Numeric values are sent as numbers, "true"/"false" as booleans, else strings.
        payload[params.reasoning_param.trim()] = match val.parse::<f64>() {
            Ok(n) if n.fract() == 0.0 => json!(n as i64),
            Ok(n) => json!(n),
            Err(_) if val.eq_ignore_ascii_case("true") => json!(true),
            Err(_) if val.eq_ignore_ascii_case("false") => json!(false),
            Err(_) => json!(val),
        };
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
            "Local backend not reachable at {base_url}. Start FastFlowLM (or fix the endpoint in Settings) and retry."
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

    #[test]
    fn rejects_non_local_endpoints() {
        assert!(Provider::new("https://api.openai.com/v1", None).is_err());
        assert!(Provider::new("http://127.0.0.1:52625/v1", None).is_ok());
        assert!(Provider::new("http://localhost:52625/v1/", None).is_ok());
    }

    #[test]
    fn payload_has_expected_fields() {
        let p = ChatParams {
            model: "test-model".into(),
            temperature: 0.2,
            max_tokens: 128,
            reasoning_param: "reasoning_effort".into(),
            reasoning_on_value: "low".into(),
            reasoning: false,
            tools: false,
        };
        let payload = build_payload(&p, vec![json!({"role": "user", "content": "hi"})], None);
        assert_eq!(payload["model"], "test-model");
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["max_tokens"], 128);
        assert!(payload.get("reasoning_effort").is_none());
        assert!(payload.get("tools").is_none());
    }

    #[test]
    fn payload_reasoning_and_tools_optional() {
        let p = ChatParams {
            model: "m".into(),
            temperature: 0.2,
            max_tokens: 128,
            reasoning_param: "reasoning_effort".into(),
            reasoning_on_value: "high".into(),
            reasoning: true,
            tools: true,
        };
        let tools = crate::tools::specs();
        let payload = build_payload(&p, vec![], Some(&tools));
        assert_eq!(payload["reasoning_effort"], "high");
        assert_eq!(
            payload["tools"].as_array().unwrap().len(),
            crate::tools::specs().len()
        );
        assert_eq!(payload["tool_choice"], "auto");
    }

    #[test]
    fn streams_text_and_reasoning_from_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let provider = Provider::new(&format!("http://{addr}/v1"), None).unwrap();
        let payload = json!({"model": "m", "stream": true, "messages": []});
        let mut events = Vec::new();
        rt.block_on(async {
            provider
                .stream_chat(&payload, |ev| events.push(ev))
                .await;
        });
        server.join().unwrap();

        let mut text = String::new();
        let mut reasoning = String::new();
        let mut finished = None;
        for ev in &events {
            match ev {
                ProviderEvent::Delta { content, reasoning: r } => {
                    text = content.clone();
                    reasoning = r.clone();
                }
                ProviderEvent::Finished { finish_reason, prompt_tokens, completion_tokens, .. } => {
                    finished = Some((finish_reason.clone(), *prompt_tokens, *completion_tokens));
                }
                ProviderEvent::Error { message } => panic!("unexpected error: {message}"),
            }
        }
        assert_eq!(reasoning, "think ");
        assert_eq!(text, "Hello");
        assert_eq!(finished, Some((Some("stop".into()), Some(5), Some(2))));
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
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let provider = Provider::new(&format!("http://{addr}/v1"), None).unwrap();
        let mut events = Vec::new();
        rt.block_on(async {
            provider.stream_chat(&json!({"messages": []}), |ev| events.push(ev)).await;
        });
        assert!(matches!(&events[0], ProviderEvent::Error { message } if message.contains("503")));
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
