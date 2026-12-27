//! Conversation and message types plus conversion to OpenAI-compatible JSON.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// E.g. `image/jpeg`.
    pub mime: String,
    /// Base64-encoded image bytes.
    pub data_b64: String,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl ImageAttachment {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data_b64)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// Raw JSON string, as sent by the model.
    pub arguments: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(default = "default_tool_kind")]
    pub kind: String,
    pub function: FunctionCall,
}

fn default_tool_kind() -> String {
    "function".into()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    /// Reasoning text, kept out of the normal API content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl ChatMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: text.into(),
            reasoning: None,
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            model: None,
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: text.into(),
            reasoning: None,
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            model: None,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            reasoning: None,
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            model: None,
        }
    }

    pub fn with_images(mut self, images: Vec<ImageAttachment>) -> Self {
        self.images = images;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConversationMeta {
    pub id: String,
    pub title: String,
    pub updated_at: String,
    pub message_count: usize,
}

impl Conversation {
    pub fn new() -> Self {
        let now = now_string();
        Self {
            id: new_id(),
            title: "New conversation".into(),
            created_at: now.clone(),
            updated_at: now,
            messages: Vec::new(),
            model: None,
        }
    }

    pub fn meta(&self) -> ConversationMeta {
        ConversationMeta {
            id: self.id.clone(),
            title: self.title.clone(),
            updated_at: self.updated_at.clone(),
            message_count: self.messages.len(),
        }
    }

    /// Add a user message; sets the title from the first user message.
    pub fn push_user(&mut self, text: &str, images: Vec<ImageAttachment>) -> usize {
        if self.title == "New conversation" && !text.trim().is_empty() {
            self.title = title_from_text(text);
        }
        self.updated_at = now_string();
        self.messages.push(ChatMessage::user(text).with_images(images));
        self.messages.len() - 1
    }

    pub fn push(&mut self, msg: ChatMessage) -> usize {
        self.updated_at = now_string();
        self.messages.push(msg);
        self.messages.len() - 1
    }

    pub fn last_user_text(&self) -> Option<&str> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.as_str())
    }
}

impl Default for Conversation {
    fn default() -> Self {
        Self::new()
    }
}

pub fn now_string() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn new_id() -> String {
    let now = chrono::Utc::now();
    format!("{:x}{:06x}", now.timestamp_millis(), now.timestamp_subsec_micros() % 1_000_000)
}

pub fn title_from_text(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = line.chars().take(48).collect();
    if trimmed.len() < line.len() {
        format!("{trimmed}…")
    } else {
        trimmed
    }
}

/// Rough token estimate. ASCII text averages ~4 characters per token; non-ASCII
/// characters count as one token each. Images are counted conservatively.
pub fn estimate_tokens_text(text: &str) -> u32 {
    let mut ascii = 0usize;
    let mut non_ascii = 0usize;
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    ((ascii + 3) / 4 + non_ascii) as u32
}

pub fn estimate_image_tokens(_image: &ImageAttachment) -> u32 {
    512
}

pub fn estimate_message_tokens(msg: &ChatMessage) -> u32 {
    let mut t = 4 + estimate_tokens_text(&msg.content);
    if let Some(r) = &msg.reasoning {
        t += estimate_tokens_text(r);
    }
    for img in &msg.images {
        t += estimate_image_tokens(img);
    }
    for tc in &msg.tool_calls {
        t += 8 + estimate_tokens_text(&tc.function.name) + estimate_tokens_text(&tc.function.arguments);
    }
    t
}

pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> u32 {
    messages.iter().map(estimate_message_tokens).sum()
}

/// Drop the oldest messages until the prompt fits `budget` tokens. The newest
/// exchange is always kept. Removes whole turns (up to the next user message) so
/// that an assistant tool call is never orphaned.
pub fn trim_to_budget(messages: &mut Vec<ChatMessage>, budget: u32) {
    let mut total = estimate_messages_tokens(messages);
    while total > budget && messages.len() > 1 {
        // Find where the next user message starts; drop everything before it.
        let next_user = messages.iter().skip(1).position(|m| m.role == Role::User);
        match next_user {
            Some(rel) => {
                let idx = rel + 1;
                let removed = messages.drain(..idx).collect::<Vec<_>>();
                total -= estimate_messages_tokens(&removed);
            }
            None => {
                // Only one turn left: keep the last message, drop the rest.
                let last = messages.pop().unwrap();
                messages.clear();
                messages.push(last);
                break;
            }
        }
    }
}

/// Convert our messages plus a system prompt into OpenAI chat-completions JSON.
pub fn messages_to_api(system_prompt: &str, messages: &[ChatMessage]) -> Vec<Value> {
    let mut out = Vec::new();
    if !system_prompt.trim().is_empty() {
        out.push(json!({"role": "system", "content": system_prompt}));
    }
    for m in messages {
        match m.role {
            Role::System => {
                out.push(json!({"role": "system", "content": m.content}));
            }
            Role::User => {
                if m.images.is_empty() {
                    out.push(json!({"role": "user", "content": m.content}));
                } else {
                    let mut parts = Vec::new();
                    if !m.content.is_empty() {
                        parts.push(json!({"type": "text", "text": m.content}));
                    }
                    for img in &m.images {
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {"url": img.data_url()}
                        }));
                    }
                    out.push(json!({"role": "user", "content": parts}));
                }
            }
            Role::Assistant => {
                let mut v = json!({"role": "assistant", "content": m.content});
                if !m.tool_calls.is_empty() {
                    let calls: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {"name": tc.function.name, "arguments": tc.function.arguments}
                            })
                        })
                        .collect();
                    v["tool_calls"] = Value::Array(calls);
                }
                out.push(v);
            }
            Role::Tool => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
                    "content": m.content
                }));
                // Chat Completions has no standard way to put an image inside a
                // `tool` message, so tool-produced images (screen captures) follow
                // as a user message carrying the image parts.
                if !m.images.is_empty() {
                    let mut parts = Vec::new();
                    for img in &m.images {
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {"url": img.data_url()}
                        }));
                    }
                    let caption = m
                        .images
                        .iter()
                        .filter_map(|i| i.label.clone())
                        .next()
                        .map(|l| format!("Image from tool result: {l}"))
                        .unwrap_or_else(|| "Image from tool result".into());
                    parts.push(json!({"type": "text", "text": caption}));
                    out.push(json!({"role": "user", "content": parts}));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_conversion_text_only() {
        let msgs = vec![ChatMessage::user("hi"), ChatMessage::assistant("hello")];
        let api = messages_to_api("sys", &msgs);
        assert_eq!(api.len(), 3);
        assert_eq!(api[0]["role"], "system");
        assert_eq!(api[1]["content"], "hi");
        assert_eq!(api[2]["content"], "hello");
    }

    #[test]
    fn api_conversion_with_image() {
        let img = ImageAttachment {
            mime: "image/jpeg".into(),
            data_b64: "AAAA".into(),
            width: 10,
            height: 10,
            label: None,
        };
        let msgs = vec![ChatMessage::user("what is this?").with_images(vec![img])];
        let api = messages_to_api("", &msgs);
        assert_eq!(api.len(), 1);
        let content = api[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/jpeg;base64,AAAA");
    }

    #[test]
    fn api_conversion_tool_call_and_result() {
        let mut a = ChatMessage::assistant("");
        a.tool_calls.push(ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "calculator".into(),
                arguments: "{\"expression\":\"1+1\"}".into(),
            },
        });
        let t = ChatMessage::tool("c1", "2");
        let api = messages_to_api("", &[a, t]);
        assert_eq!(api[0]["tool_calls"][0]["id"], "c1");
        assert_eq!(api[0]["tool_calls"][0]["function"]["name"], "calculator");
        assert_eq!(api[1]["role"], "tool");
        assert_eq!(api[1]["tool_call_id"], "c1");
        assert_eq!(api[1]["content"], "2");
    }

    #[test]
    fn token_estimation_is_positive() {
        assert!(estimate_tokens_text("hello world") > 0);
        assert_eq!(estimate_tokens_text(""), 0);
        let m = ChatMessage::user("hello");
        assert!(estimate_message_tokens(&m) >= 4);
    }

    #[test]
    fn trim_removes_whole_oldest_turns() {
        let mut msgs = vec![
            ChatMessage::user("first turn ".repeat(20).as_str()),
            ChatMessage::assistant("answer ".repeat(20).as_str()),
            ChatMessage::user("second"),
            ChatMessage::assistant("ok"),
        ];
        let before = msgs.len();
        let total = estimate_messages_tokens(&msgs);
        trim_to_budget(&mut msgs, total / 2);
        assert!(msgs.len() < before);
        assert_eq!(msgs[0].content, "second");
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn trim_keeps_last_message_even_when_over_budget() {
        let mut msgs = vec![ChatMessage::user(&"x".repeat(10_000))];
        trim_to_budget(&mut msgs, 10);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn title_truncates() {
        let t = title_from_text("  hello   world  ");
        assert_eq!(t, "hello world");
        let long = title_from_text(&"a".repeat(80));
        assert!(long.chars().count() <= 49);
    }

    #[test]
    fn tool_message_with_image_emits_image_user_message() {
        let img = ImageAttachment {
            mime: "image/png".into(),
            data_b64: "AAAA".into(),
            width: 10,
            height: 5,
            label: Some("Monitor · 10×5".into()),
        };
        let msgs = vec![ChatMessage::tool("call_1", "Screenshot captured").with_images(vec![img])];
        let api = messages_to_api("", &msgs);
        assert_eq!(api.len(), 2);
        assert_eq!(api[0]["role"], "tool");
        assert_eq!(api[0]["content"], "Screenshot captured");
        assert_eq!(api[1]["role"], "user");
        let parts = api[1]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "image_url");
        assert_eq!(parts[0]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert_eq!(parts[1]["type"], "text");
    }

    #[test]
    fn tool_message_without_image_stays_text_only() {
        let msgs = vec![ChatMessage::tool("call_1", "42")];
        let api = messages_to_api("", &msgs);
        assert_eq!(api.len(), 1);
        assert_eq!(api[0]["role"], "tool");
    }
}