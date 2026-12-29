//! Conversation and message types plus conversion to OpenAI-compatible JSON.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use chrono::Offset;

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
    /// Source tag for an escalated or fallback answer, e.g. a configured label or
    /// the configured escalation label plus " fallback". None for an ordinary local answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Inline notice shown under the message (unreachable, vision disabled,
    /// "Reasoning hit max_tokens", canceled/timeout, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// Set when the message is an escalated answer whose retry actions make
    /// sense (truncated or failed escalation).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retryable: bool,
    /// Compact compute/routing attribution for assistant turns (optional so
    /// history written by older versions still loads).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<crate::trace::RoutingTrace>,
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
            source: None,
            notice: None,
            retryable: false,
            trace: None,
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
            source: None,
            notice: None,
            retryable: false,
            trace: None,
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
            source: None,
            notice: None,
            retryable: false,
            trace: None,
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
    /// Escalation state pinned for this chat (sticky routing, pinned date and
    /// reasoning effort). Resets on + New or Back to Local.
    #[serde(default)]
    pub escalation: EscalationState,
}

/// Per-conversation escalation memory, persisted with the chat.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EscalationState {
    /// Subsequent user turns route directly to the escalated model.
    pub sticky: bool,
    /// YYYY-MM-DD captured on first escalation so midnight rollover does not
    /// invalidate the server's prompt cache.
    pub pinned_date: Option<String>,
    /// Reasoning effort pinned for the session on first escalation.
    pub pinned_reasoning_effort: Option<String>,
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
            escalation: EscalationState::default(),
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

/// `Current date/time: YYYY-MM-DD HH:MM (Weekday, UTC±HH:MM)` for a given
/// local clock reading, using that clock's UTC offset (including DST).
pub fn live_time_line<Tz: chrono::TimeZone>(now: &chrono::DateTime<Tz>) -> String {
    let total = now.offset().fix().local_minus_utc();
    let sign = if total < 0 { '-' } else { '+' };
    let abs = total.unsigned_abs();
    let local = now.naive_local();
    format!(
        "Current date/time: {} ({}, UTC{}{:02}:{:02})",
        local.format("%Y-%m-%d %H:%M"),
        local.format("%A"),
        sign,
        abs / 3600,
        (abs % 3600) / 60
    )
}

/// Live local date/time line for the OS local timezone, computed fresh on every
/// call (never cached, never hardcoded).
pub fn local_time_line() -> String {
    live_time_line(&chrono::Local::now())
}

/// Prefix-cache-safe live time injection: appends the timestamp to the content
/// of the latest user message, AFTER the static system prompt and all stable
/// history. The system prompt and tool schemas are untouched, and the stored
/// conversation is never modified (only the API copy sent this request).
pub fn inject_live_time(api_messages: &mut [Value], line: &str) {
    let Some(msg) = api_messages
        .iter_mut()
        .rev()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
    else {
        return;
    };
    match msg.get_mut("content") {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                s.push_str("\n\n");
            }
            s.push_str(line);
        }
        Some(Value::Array(parts)) => {
            parts.push(json!({"type": "text", "text": line}));
        }
        _ => {
            msg["content"] = Value::String(line.to_string());
        }
    }
}

/// Vision geometry of the active FLM model, used for image-token estimates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisionModel {
    /// Qwen3.5: sides round to a multiple of 32 px, one soft token per 32×32 block.
    Qwen35,
    /// Gemma 4 vision tower (Gemma4 / Nemotron Bolt E4B): patch 16, pooling 3
    /// (48 px soft-token grid), at most `budget` soft tokens per image.
    Gemma4 { budget: u32 },
}

impl VisionModel {
    /// Pick the estimator from the model id. Nemotron Bolt E4B's vision tower
    /// is Gemma 4 E4B's, so its ids share the Gemma 4 geometry.
    pub fn for_model(model: &str, gemma4_budget: u32) -> Self {
        let m = model.to_ascii_lowercase();
        if m.contains("gemma4") || m.contains("nemotron") {
            VisionModel::Gemma4 { budget: gemma4_budget.max(1) }
        } else {
            VisionModel::Qwen35
        }
    }
}

/// Qwen3.5 vision token estimate: FLM rounds each side to a multiple of 32 px
/// (patch 16 × merge 2; `nearbyint`, ties to even), and one 32×32 block becomes
/// one soft token. 1280×720 -> 880 soft tokens + 2 image markers = 882, matching
/// FLM's docs. 1024×640 -> 642, 2560×1600 -> 4002, 4096×4096 -> 16,386.
fn estimate_qwen35_image_tokens(image: &ImageAttachment) -> u32 {
    fn round32(v: u32) -> u32 {
        let blocks = (v.max(1) as f32 / 32.0).round_ties_even();
        ((blocks * 32.0) as u32).max(32)
    }
    let w = round32(image.width) as u64;
    let h = round32(image.height) as u64;
    let soft = ((w * h) / 1024).max(1) as u32;
    soft + 2
}

/// Gemma 4 vision token estimate, mirroring FLM's
/// `aspect_ratio_preserving_resize`: patch 16, pooling kernel 3, so each soft
/// token covers a 48×48 px block; the image is scaled to at most
/// `budget * 3 * 3` patches and each side is floored to a multiple of 48 px.
/// One `boi` token precedes the soft tokens, so +1 marker. A 2560×1440
/// screenshot at budget 1120 -> 2112×1200 = 1100 soft tokens (+1 = 1101).
fn estimate_gemma4_image_tokens(image: &ImageAttachment, budget: u32) -> u32 {
    const PATCH: f64 = 16.0;
    const POOL: f64 = 3.0;
    const SIDE: f64 = PATCH * POOL;
    let w = image.width.max(1) as f64;
    let h = image.height.max(1) as f64;
    let max_patches = budget.max(1) as f64 * POOL * POOL;
    let target_px = max_patches * PATCH * PATCH;
    let factor = (target_px / (w * h)).sqrt();
    let mut tw = (factor * w / SIDE).floor() * SIDE;
    let mut th = (factor * h / SIDE).floor() * SIDE;
    if th == 0.0 && tw == 0.0 {
        tw = SIDE;
        th = SIDE;
    } else if th == 0.0 {
        th = SIDE;
        tw = tw.max(SIDE).min((max_patches / (POOL * POOL)).floor() * SIDE);
    } else if tw == 0.0 {
        tw = SIDE;
        th = th.max(SIDE).min((max_patches / (POOL * POOL)).floor() * SIDE);
    }
    let patches = (th / PATCH) * (tw / PATCH);
    let soft = (patches / (POOL * POOL)).floor().max(1.0) as u32;
    soft + 1
}

/// Token estimate for one image under the active model's vision geometry.
pub fn estimate_image_tokens(image: &ImageAttachment, vision: VisionModel) -> u32 {
    match vision {
        VisionModel::Qwen35 => estimate_qwen35_image_tokens(image),
        VisionModel::Gemma4 { budget } => estimate_gemma4_image_tokens(image, budget),
    }
}

pub fn estimate_message_tokens(msg: &ChatMessage, vision: VisionModel) -> u32 {
    let mut t = 4 + estimate_tokens_text(&msg.content);
    if let Some(r) = &msg.reasoning {
        t += estimate_tokens_text(r);
    }
    for img in &msg.images {
        t += estimate_image_tokens(img, vision);
    }
    for tc in &msg.tool_calls {
        t += 8 + estimate_tokens_text(&tc.function.name) + estimate_tokens_text(&tc.function.arguments);
    }
    t
}

pub fn estimate_messages_tokens(messages: &[ChatMessage], vision: VisionModel) -> u32 {
    messages.iter().map(|m| estimate_message_tokens(m, vision)).sum()
}

/// Drop the oldest messages until the prompt fits `budget` tokens. The newest
/// exchange is always kept. Removes whole turns (up to the next user message) so
/// that an assistant tool call is never orphaned; a single remaining turn is
/// never split, even if it alone exceeds the budget.
pub fn trim_to_budget(messages: &mut Vec<ChatMessage>, budget: u32, vision: VisionModel) {
    let mut total = estimate_messages_tokens(messages, vision);
    while total > budget {
        // Find where the next user message starts; drop everything before it.
        // When no later user message exists, everything left belongs to the
        // current turn: keep it intact rather than orphaning tool calls.
        let next_user = messages.iter().skip(1).position(|m| m.role == Role::User);
        match next_user {
            Some(rel) => {
                let idx = rel + 1;
                let removed = messages.drain(..idx).collect::<Vec<_>>();
                total -= estimate_messages_tokens(&removed, vision);
            }
            None => {
                break;
            }
        }
    }
}

/// Extra instruction appended when tools are on. Small local models often
/// answer from memory or describe a calculation instead of calling the tool;
/// this reminder is kept short so it does not crowd the context.
pub const TOOLS_ACTIVE_NOTE: &str = "\n\nTOOLS ARE ENABLED: emit the tool call and stop; its result arrives next. Use the math tools, not mental math. For graphs write a ```saccade-plot block containing only JSON (title, x_label, y_label, series of {name, points, color}); cite research facts as [S1], [S2]; write math as LaTeX in $...$ or $$...$$.";

/// Full system prompt for one request: the user's configured prompt, the
/// tools reminder when tools are advertised, and the research addendum.
pub fn build_system_prompt(base: &str, tools_enabled: bool, mode: crate::config::SearchMode) -> String {
    // Known wording typo in older saved/custom prompts; harmless targeted fix.
    let mut prompt = base.trim_end().replace("for to solve another", "to solve another");
    if tools_enabled {
        prompt.push_str(TOOLS_ACTIVE_NOTE);
    }
    prompt.push_str(crate::research::prompt_addendum(mode));
    prompt
}

/// Token estimate for compact JSON schema text. Qwen/FLM's BPE tokenizer spends
/// more tokens on quotes, colons, braces and underscored names than prose:
/// measured against FLM's reported prompt_tokens for the tool array, the
/// serialized schema averages ~3.1 characters per token (vs 4 for prose).
/// Keeps the request estimate and trim budget honest for JSON schemas.
pub fn estimate_schema_tokens(text: &str) -> u32 {
    let chars = text.chars().count() as f32;
    (chars / 3.1).ceil() as u32
}

/// Token estimate for an OpenAI `tools` array (serialized schema text).
pub fn estimate_tools_tokens(tools: &[Value]) -> u32 {
    let text = serde_json::to_string(tools).unwrap_or_default();
    estimate_schema_tokens(&text)
}

/// Cap oversized tool results before they go back to the model. Research
/// pages and file reads can be thousands of characters; a small context
/// window would otherwise be filled by a single tool message.
pub fn truncate_tool_outputs(messages: &mut [ChatMessage], max_chars: usize) {
    for m in messages.iter_mut() {
        if m.role == Role::Tool && m.content.chars().count() > max_chars {
            let mut cut: String = m.content.chars().take(max_chars).collect();
            cut.push_str("\n…[tool output truncated to fit the context window]");
            m.content = cut;
        }
    }
}

/// Remove image attachments from everything before the current (last) user
/// turn in the API copy. Stored conversations keep their images; only the
/// outbound request is trimmed, replacing a dropped image with a short text
/// note so the model knows a picture was there. Returns how many were dropped.
pub fn drop_stale_images(messages: &mut [ChatMessage]) -> usize {
    let Some(last_user) = messages.iter().rposition(|m| m.role == Role::User) else {
        return 0;
    };
    let mut dropped = 0;
    for m in messages.iter_mut().take(last_user) {
        if m.images.is_empty() {
            continue;
        }
        dropped += m.images.len();
        m.images.clear();
        if !m.content.trim().is_empty() {
            m.content.push_str("\n[earlier image omitted]");
        } else {
            m.content.push_str("[earlier image omitted]");
        }
    }
    dropped
}

/// Char/token breakdown of one outbound request (never includes text content).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SectionEstimate {
    pub system_chars: usize,
    pub system_tokens: u32,
    pub tools_count: usize,
    pub tools_chars: usize,
    pub tools_tokens: u32,
    pub messages: usize,
    pub history_messages: usize,
    pub history_tokens: u32,
    pub user_chars: usize,
    pub user_tokens: u32,
    pub assistant_chars: usize,
    pub assistant_tokens: u32,
    pub tool_msgs: usize,
    pub tool_chars: usize,
    pub tool_tokens: u32,
    pub images: usize,
    pub images_desc: String,
    pub image_tokens: u32,
    pub live_time_chars: usize,
    pub live_time_tokens: u32,
    pub total_est_tokens: u32,
}

/// Per-tool serialized sizes for the request log.
pub fn tool_breakdown(tools: &[Value]) -> Vec<(String, usize, u32)> {
    tools
        .iter()
        .map(|t| {
            let name = t["function"]["name"].as_str().unwrap_or("?").to_string();
            let s = serde_json::to_string(t).unwrap_or_default();
            (name, s.chars().count(), estimate_schema_tokens(&s))
        })
        .collect()
}

/// Estimate each section exactly as it is sent: the live time line is counted
/// in the latest user message (it is appended to it on the wire).
pub fn estimate_sections(
    system_prompt: &str,
    tools: Option<&[Value]>,
    messages: &[ChatMessage],
    time_line: &str,
    vision: VisionModel,
) -> SectionEstimate {
    let mut e = SectionEstimate::default();
    e.system_chars = system_prompt.chars().count();
    e.system_tokens = estimate_tokens_text(system_prompt);
    if let Some(t) = tools {
        e.tools_count = t.len();
        let s = serde_json::to_string(t).unwrap_or_default();
        e.tools_chars = s.chars().count();
        e.tools_tokens = estimate_schema_tokens(&s);
    }
    let last_user = messages.iter().rposition(|m| m.role == Role::User);
    for (i, m) in messages.iter().enumerate() {
        match m.role {
            Role::User => {
                let chars = m.content.chars().count() + if Some(i) == last_user { time_line.chars().count() + 2 } else { 0 };
                let toks = estimate_tokens_text(&m.content)
                    + if Some(i) == last_user { estimate_tokens_text(time_line) + 1 } else { 0 };
                if Some(i) == last_user {
                    e.user_chars = chars;
                    e.user_tokens = toks;
                } else {
                    e.history_messages += 1;
                    e.history_tokens += toks + 4;
                }
                for img in &m.images {
                    e.images += 1;
                    e.image_tokens += estimate_image_tokens(img, vision);
                    e.images_desc.push_str(&format!("{}x{} {} b64chars={}; ", img.width, img.height, img.mime, img.data_b64.len()));
                }
            }
            Role::Assistant => {
                e.assistant_chars += m.content.chars().count();
                e.assistant_tokens += estimate_tokens_text(&m.content) + 4;
                if let Some(r) = &m.reasoning {
                    e.assistant_chars += r.chars().count();
                }
            }
            Role::Tool => {
                e.tool_msgs += 1;
                e.tool_chars += m.content.chars().count();
                e.tool_tokens += estimate_tokens_text(&m.content) + 4;
                for img in &m.images {
                    e.images += 1;
                    e.image_tokens += estimate_image_tokens(img, vision);
                    e.images_desc.push_str(&format!("{}x{} {} b64chars={}; ", img.width, img.height, img.mime, img.data_b64.len()));
                }
            }
            Role::System => {}
        }
    }
    e.messages = messages.len();
    e.live_time_chars = time_line.chars().count();
    e.live_time_tokens = estimate_tokens_text(time_line);
    e.total_est_tokens = e.system_tokens
        + e.tools_tokens
        + e.history_tokens
        + e.user_tokens
        + e.assistant_tokens
        + e.tool_tokens
        + e.image_tokens
        + 6 * (messages.len() as u32 + 1);
    e
}

impl SectionEstimate {
    pub fn log_line(&self) -> String {
        format!(
            "system={}ch/{}tok tools={}({}ch/{}tok) messages={} user={}ch/{}tok history={}msgs/{}tok assistant={}ch/{}tok tool_msgs={}({}ch/{}tok) images={}[{}]/{}est live_time={}ch/{}tok total_est={}tok",
            self.system_chars, self.system_tokens,
            self.tools_count, self.tools_chars, self.tools_tokens,
            self.messages, self.user_chars, self.user_tokens,
            self.history_messages, self.history_tokens,
            self.assistant_chars, self.assistant_tokens,
            self.tool_msgs, self.tool_chars, self.tool_tokens,
            self.images, self.images_desc.trim(), self.image_tokens,
            self.live_time_chars, self.live_time_tokens, self.total_est_tokens,
        )
    }
}

/// Build the messages that are actually sent for one request: drop old turns
/// until the conversation fits the configured context after reserving room
/// for the answer, the system prompt and the tool schemas.
///
/// Returns the trimmed copy and whether anything was dropped.
pub fn trim_for_request(
    messages: &[ChatMessage],
    context_tokens: u32,
    max_tokens: u32,
    system_prompt: &str,
    tools: Option<&[Value]>,
    history_cap_tokens: u32,
    vision: VisionModel,
) -> (Vec<ChatMessage>, bool) {
    let reserved = estimate_tokens_text(system_prompt)
        + tools.map(estimate_tools_tokens).unwrap_or(0)
        + REQUEST_SAFETY_TOKENS;
    let context_budget = context_tokens
        .saturating_sub(max_tokens)
        .saturating_sub(reserved)
        .max(128);
    let mut out = messages.to_vec();
    // The empty streaming placeholder is not conversation content; a retry or
    // a failed stream can leave one at the tail, which would otherwise be
    // counted in the outbound summary (asst=1/0ch) and sent.
    strip_trailing_placeholders(&mut out);
    let before = out.len();
    // Stale screenshots from earlier turns are not resent; the current turn's
    // images stay.
    drop_stale_images(&mut out);
    // `history_cap_tokens` limits prior conversation only: the current turn's
    // text/image/tool messages still count against the real context budget.
    let last_user = out.iter().rposition(|m| m.role == Role::User).unwrap_or(0);
    let current_tokens = estimate_messages_tokens(&out[last_user..], vision);
    let budget = if history_cap_tokens > 0 {
        context_budget.min(current_tokens.saturating_add(history_cap_tokens))
    } else {
        context_budget
    };
    trim_to_budget(&mut out, budget, vision);
    // A single huge tool result can still exceed what is left of the budget:
    // cap each tool message at a few characters per remaining token.
    let cap_chars = (budget as usize).saturating_mul(3).clamp(600, 12_000);
    truncate_tool_outputs(&mut out, cap_chars);
    truncate_oversized_turn(&mut out, budget, vision);
    let dropped = out.len() != before;
    (out, dropped)
}

/// Marker put in front of a current-turn message that had to be cut to fit the
/// context window.
pub const TRUNCATED_TURN_MARKER: &str =
    "[Earlier part of this message was truncated to fit the context window.]\n\n";

/// `trim_to_budget` never splits the current turn, so one huge pasted message
/// can still exceed the window and make the backend reject the whole request
/// with a context-length error. Keep the most recent text (the tail) and mark
/// the cut. Returns true when anything was shortened.
pub fn truncate_oversized_turn(messages: &mut [ChatMessage], budget: u32, vision: VisionModel) -> bool {
    let mut changed = false;
    for _ in 0..8 {
        let total = estimate_messages_tokens(messages, vision);
        if total <= budget {
            break;
        }
        let Some((idx, est)) = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == Role::User && estimate_tokens_text(&m.content) > 32)
            .map(|(i, m)| (i, estimate_tokens_text(&m.content)))
            .max_by_key(|(_, e)| *e)
        else {
            break;
        };
        let over = total - budget;
        let marker = estimate_tokens_text(TRUNCATED_TURN_MARKER);
        let keep = est.saturating_sub(over.saturating_add(marker)).max(32);
        if keep >= est {
            break;
        }
        let tail = tail_for_tokens(&messages[idx].content, keep);
        let mut new_content = String::with_capacity(TRUNCATED_TURN_MARKER.len() + tail.len());
        new_content.push_str(TRUNCATED_TURN_MARKER);
        new_content.push_str(tail);
        messages[idx].content = new_content;
        changed = true;
    }
    changed
}

/// Longest suffix of `text` whose token estimate fits `tokens`.
fn tail_for_tokens(text: &str, tokens: u32) -> &str {
    let limit = tokens as f32;
    let mut used = 0f32;
    let mut start = text.len();
    for (i, c) in text.char_indices().rev() {
        let w = if c.is_ascii() { 0.25 } else { 1.0 };
        if used + w > limit {
            break;
        }
        used += w;
        start = i;
    }
    &text[start..]
}

/// Drop trailing empty assistant placeholders (the streaming slot) so they are
/// never counted, estimated or serialized as conversation content.
pub fn strip_trailing_placeholders(messages: &mut Vec<ChatMessage>) {
    while matches!(
        messages.last(),
        Some(m) if m.role == Role::Assistant
            && m.content.trim().is_empty()
            && m.tool_calls.is_empty()
            && m.images.is_empty()
            && m.reasoning.as_deref().unwrap_or("").trim().is_empty()
    ) {
        messages.pop();
    }
}

/// Brief user-turn instruction appended when the tool-call budget is spent or
/// a stuck tool loop is stopped. The request that follows is sent with tools
/// omitted so the model has to finish from the tool results it already has.
pub const FINAL_SYNTHESIS_PROMPT: &str = "Tool use is now closed for this turn. Answer the user's question from the tool results already in the conversation. Do not request any more tools. Clearly separate what is verified by the tool results from anything you could not verify.";

/// Notice shown when the configured tool-round cap was reached.
pub fn tool_round_limit_notice(rounds: usize) -> String {
    format!("Stopped after {rounds} tool rounds.")
}

/// Notice shown when identical failing tool calls stopped the loop early.
pub fn repeated_tool_failure_notice(tool: &str, repeats: usize) -> String {
    format!("Stopped early after {repeats} identical failures of `{tool}`.")
}

/// Plain-text composition of an answer and its optional inline notice.
///
/// The notice is always its own block separated by a blank line; it is never
/// glued directly onto the assistant's sentence. Empty content yields the
/// notice alone.
pub fn compose_with_notice(content: &str, notice: Option<&str>) -> String {
    let content = content.trim_end();
    let notice = notice.map(str::trim).filter(|n| !n.is_empty());
    match (content.is_empty(), notice) {
        (true, Some(n)) => n.to_string(),
        (true, None) => String::new(),
        (false, Some(n)) => format!("{content}\n\n{n}"),
        (false, None) => content.to_string(),
    }
}

/// Tokens kept free for chat-template overhead, token-estimate error and
/// framing, in addition to the answer budget.
pub const REQUEST_SAFETY_TOKENS: u32 = 192;

/// Convert our messages plus a system prompt into OpenAI chat-completions JSON.
///
/// Tool messages are kept in a contiguous run immediately after the assistant
/// message whose `tool_calls` they answer (templates resolve a tool result by
/// its call id or by order). Tool-produced image messages are deferred until
/// after the whole run, so one screenshot result cannot split another tool
/// result away from its call. A tool result whose id is missing or mismatched
/// is paired with the next unused call of that assistant message; a tool
/// result with no matching call is dropped rather than producing an invalid
/// request.
pub fn messages_to_api(system_prompt: &str, messages: &[ChatMessage]) -> Vec<Value> {
    let mut out = Vec::new();
    if !system_prompt.trim().is_empty() {
        out.push(json!({"role": "system", "content": system_prompt}));
    }
    // (call id, used by a tool result already emitted)
    let mut pending_calls: Vec<(String, bool)> = Vec::new();
    let mut deferred_images: Vec<Value> = Vec::new();
    let flush_images = |out: &mut Vec<Value>, deferred: &mut Vec<Value>| {
        if !deferred.is_empty() {
            out.append(deferred);
        }
    };
    for m in messages {
        if m.role != Role::Tool {
            flush_images(&mut out, &mut deferred_images);
        }
        match m.role {
            Role::System => {
                out.push(json!({"role": "system", "content": m.content}));
                pending_calls.clear();
            }
            Role::User => {
                pending_calls.clear();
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
                pending_calls = m
                    .tool_calls
                    .iter()
                    .map(|tc| (tc.id.trim().to_string(), false))
                    .collect();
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
                let raw_id = m.tool_call_id.as_deref().map(str::trim).unwrap_or("");
                let mut paired: Option<(usize, String)> = None;
                if !raw_id.is_empty() {
                    if let Some(pos) = pending_calls
                        .iter()
                        .position(|(id, used)| !*used && id == raw_id)
                    {
                        paired = Some((pos, raw_id.to_string()));
                    } else if let Some(pos) = pending_calls.iter().position(|(id, _)| id == raw_id) {
                        paired = Some((pos, raw_id.to_string()));
                    }
                }
                if paired.is_none() {
                    if let Some(pos) = pending_calls
                        .iter()
                        .position(|(id, used)| !*used && !id.is_empty())
                    {
                        let id = pending_calls[pos].0.clone();
                        paired = Some((pos, id));
                    }
                }
                let Some((pos, call_id)) = paired else {
                    // No assistant tool call can answer this result; sending an
                    // orphan tool message would be rejected by chat templates.
                    continue;
                };
                pending_calls[pos].1 = true;
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": m.content
                }));
                // Chat Completions has no standard way to put an image inside a
                // `tool` message, so tool-produced images follow the tool run as
                // a user message carrying the image parts.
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
                    deferred_images.push(json!({"role": "user", "content": parts}));
                }
            }
        }
    }
    flush_images(&mut out, &mut deferred_images);
    out
}

/// Whether an idle gap should start a fresh conversation before the next chat.
/// `minutes == 0` disables the reset; an in-flight turn or an empty
/// conversation is never reset.
pub fn should_start_new_chat(idle_secs: u64, minutes: u32, has_messages: bool, busy: bool) -> bool {
    minutes > 0 && !busy && has_messages && idle_secs >= u64::from(minutes) * 60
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
    fn image_token_estimate_matches_qwen35_grid() {
        let img = |w, h| ImageAttachment { mime: "image/jpeg".into(), data_b64: String::new(), width: w, height: h, label: None };
        let q = VisionModel::Qwen35;
        assert_eq!(estimate_image_tokens(&img(1280, 720), q), 882);
        assert_eq!(estimate_image_tokens(&img(1024, 640), q), 642);
        assert_eq!(estimate_image_tokens(&img(2560, 1600), q), 4002);
        assert_eq!(estimate_image_tokens(&img(4096, 4096), q), 16_386);
    }

    #[test]
    fn gemma4_image_token_estimate_matches_vision_geometry() {
        let img = |w, h| ImageAttachment { mime: "image/jpeg".into(), data_b64: String::new(), width: w, height: h, label: None };
        let g = |budget| VisionModel::Gemma4 { budget };
        // Budget 1120 is the largest FLM allows: a 2K capture becomes ~2112x1200.
        assert_eq!(estimate_image_tokens(&img(2560, 1440), g(1120)), 1101);
        assert_eq!(estimate_image_tokens(&img(2560, 1600), g(1120)), 1093);
        assert_eq!(estimate_image_tokens(&img(3840, 2160), g(1120)), 1101);
        // Model default budget 280 caps any large screenshot at ~1008x624.
        assert_eq!(estimate_image_tokens(&img(1024, 640), g(280)), 274);
        assert_eq!(estimate_image_tokens(&img(1280, 720), g(280)), 265);
        assert_eq!(estimate_image_tokens(&img(2560, 1600), g(280)), 274);
        assert_eq!(estimate_image_tokens(&img(2560, 1440), g(560)), 528);
        // Model-id dispatch: Nemotron Bolt E4B uses Gemma 4's vision tower.
        assert_eq!(VisionModel::for_model("nemotron-3.5-bolt-e4b-dflash", 1120), g(1120));
        assert_eq!(VisionModel::for_model("nemotron3.5-bolt-dflash:e4b", 1120), g(1120));
        assert_eq!(VisionModel::for_model("gemma4-it:e4b", 1120), g(1120));
        assert_eq!(VisionModel::for_model("qwen3.5-dflash2:9b", 1120), VisionModel::Qwen35);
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
        assert!(estimate_message_tokens(&m, VisionModel::Qwen35) >= 4);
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
        let total = estimate_messages_tokens(&msgs, VisionModel::Qwen35);
        trim_to_budget(&mut msgs, total / 2, VisionModel::Qwen35);
        assert!(msgs.len() < before);
        assert_eq!(msgs[0].content, "second");
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn trim_keeps_last_message_even_when_over_budget() {
        let mut msgs = vec![ChatMessage::user(&"x".repeat(10_000))];
        trim_to_budget(&mut msgs, 10, VisionModel::Qwen35);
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
        let mut call = ChatMessage::assistant("");
        call.tool_calls.push(ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "capture_screen".into(), arguments: "{}".into() },
        });
        let msgs = vec![
            call,
            ChatMessage::tool("call_1", "Screenshot captured").with_images(vec![img]),
        ];
        let api = messages_to_api("", &msgs);
        assert_eq!(api.len(), 3);
        assert_eq!(api[1]["role"], "tool");
        assert_eq!(api[1]["tool_call_id"], "call_1");
        assert_eq!(api[1]["content"], "Screenshot captured");
        assert_eq!(api[2]["role"], "user");
        let parts = api[2]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "image_url");
        assert_eq!(parts[0]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert_eq!(parts[1]["type"], "text");
    }

    #[test]
    fn tool_message_without_image_stays_text_only() {
        let mut call = ChatMessage::assistant("");
        call.tool_calls.push(ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "calculator".into(), arguments: "{}".into() },
        });
        let msgs = vec![call, ChatMessage::tool("call_1", "42")];
        let api = messages_to_api("", &msgs);
        assert_eq!(api.len(), 2);
        assert_eq!(api[1]["role"], "tool");
        assert_eq!(api[1]["tool_call_id"], "call_1");
    }

    #[test]
    fn tool_images_are_deferred_until_the_tool_run_ends() {
        let img = ImageAttachment {
            mime: "image/png".into(),
            data_b64: "AAAA".into(),
            width: 10,
            height: 5,
            label: None,
        };
        let mut call = ChatMessage::assistant("");
        for (id, name) in [("c1", "capture_screen"), ("c2", "calculator")] {
            call.tool_calls.push(ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: FunctionCall { name: name.into(), arguments: "{}".into() },
            });
        }
        let msgs = vec![
            call,
            ChatMessage::tool("c1", "shot").with_images(vec![img]),
            ChatMessage::tool("c2", "4"),
        ];
        let api = messages_to_api("", &msgs);
        let roles: Vec<&str> = api.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["assistant", "tool", "tool", "user"]);
        assert_eq!(api[1]["tool_call_id"], "c1");
        assert_eq!(api[2]["tool_call_id"], "c2");
    }

    #[test]
    fn orphan_tool_result_is_dropped_and_blank_id_is_paired() {
        let mut call = ChatMessage::assistant("");
        call.tool_calls.push(ToolCall {
            id: "call_9".into(),
            kind: "function".into(),
            function: FunctionCall { name: "calculator".into(), arguments: "{}".into() },
        });
        let msgs = vec![
            ChatMessage::tool("", "42"),
            call,
            ChatMessage::tool("call_9", "7"),
            ChatMessage::tool("call_missing", "orphan"),
        ];
        let api = messages_to_api("", &msgs);
        // First result had a blank id but no preceding call: dropped. The
        // result after the call keeps its call id; the trailing orphan is
        // dropped rather than producing an unmatched tool message.
        let roles: Vec<&str> = api.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["assistant", "tool"]);
        assert_eq!(api[1]["tool_call_id"], "call_9");

        // A blank id right after the call is paired with the pending call.
        let api2 = messages_to_api("", &[msgs[1].clone(), ChatMessage::tool("", "result")]);
        assert_eq!(api2[1]["tool_call_id"], "call_9");
    }

    #[test]
    fn trailing_empty_placeholder_is_not_counted_or_serialized() {
        let msgs = vec![ChatMessage::user("hi"), ChatMessage::assistant("")];
        let (out, dropped) = trim_for_request(&msgs, 32768, 640, "sys", None, 0, VisionModel::Qwen35);
        assert_eq!(out.len(), 1);
        assert!(!dropped);
        assert_eq!(crate::trace::outbound_summary(&out), "outbound: sys=0/0ch user=1/2ch asst=0/0ch tool=0/0ch (1 msgs)");
        assert!(!crate::fastpath::RequestTemplate::new(
            &crate::provider::ChatParams { model: "m".into(), temperature: 0.0, max_tokens: 8, reasoning_param: String::new(), reasoning_on_value: String::new(), reasoning_off_value: String::new(), reasoning: false, tools: false, image_max_tokens: 0 },
            "sys",
            None,
        ).build_payload(&out, "now")["messages"].as_array().unwrap().iter().any(|m| m["role"] == "assistant"));
    }

    #[test]
    fn system_prompt_includes_tool_note_and_research_addendum() {
        use crate::config::SearchMode;
        let basic = build_system_prompt("Base prompt.", false, SearchMode::Offline);
        assert_eq!(basic, "Base prompt.");
        let tools = build_system_prompt("Base prompt.", true, SearchMode::Offline);
        assert!(tools.starts_with("Base prompt."));
        assert!(tools.contains("TOOLS ARE ENABLED"));
        let research = build_system_prompt("Base prompt.", true, SearchMode::Research);
        assert!(research.contains("RESEARCH MODE IS ON"));
        assert!(research.contains("[S1]"));
    }

    #[test]
    fn new_chat_after_idle_threshold() {
        assert!(!should_start_new_chat(299, 5, true, false));
        assert!(should_start_new_chat(300, 5, true, false));
        assert!(should_start_new_chat(900, 5, true, false));
        // Disabled, empty conversation, or busy turn never reset.
        assert!(!should_start_new_chat(900, 0, true, false));
        assert!(!should_start_new_chat(900, 5, false, false));
        assert!(!should_start_new_chat(900, 5, true, true));
        // A custom threshold is honoured.
        assert!(should_start_new_chat(60, 1, true, false));
        assert!(!should_start_new_chat(59, 1, true, false));
    }

    #[test]
    fn trim_to_budget_keeps_the_current_turn_intact() {
        // One user turn with an assistant tool call and its result: never split.
        let mut a = ChatMessage::assistant("");
        a.tool_calls.push(ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "calculator".into(), arguments: "{}".into() },
        });
        let mut msgs = vec![ChatMessage::user("big turn"), a.clone(), ChatMessage::tool("c1", "42")];
        trim_to_budget(&mut msgs, 1, VisionModel::Qwen35);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].tool_calls.len(), 1);
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn trim_for_request_drops_old_turns_but_keeps_system_and_latest() {
        let mut msgs = Vec::new();
        for i in 0..12 {
            msgs.push(ChatMessage::user(format!("question {i} {}", "detail ".repeat(40))));
            msgs.push(ChatMessage::assistant(format!("answer {i} {}", "more ".repeat(40))));
        }
        // 1608 tokens of history; with a 640-token answer budget and the safety
        // reserve, a 2000-token window cannot hold all 12 exchanges.
        let (out, trimmed) = trim_for_request(&msgs, 2000, 640, "system prompt", None, 0, VisionModel::Qwen35);
        assert!(trimmed);
        assert!(out.len() < msgs.len());
        // The newest exchange is always present.
        assert_eq!(out.last().unwrap().content, msgs.last().unwrap().content);
        assert_eq!(out[0].role, Role::User);
        let api = messages_to_api("system prompt", &out);
        assert_eq!(api[0]["role"], "system");
    }

    #[test]
    fn trim_for_request_truncates_one_oversized_user_message_to_the_tail() {
        let huge = format!("{}TAIL-MARKER", "word ".repeat(20_000));
        let msgs = vec![ChatMessage::user(huge)];
        let (out, _) = trim_for_request(&msgs, 2048, 256, "sys", None, 0, VisionModel::Qwen35);
        assert_eq!(out.len(), 1);
        assert!(out[0].content.starts_with(TRUNCATED_TURN_MARKER));
        assert!(out[0].content.ends_with("TAIL-MARKER"));
        assert!(estimate_messages_tokens(&out, VisionModel::Qwen35) <= 2048);
        // A message that already fits is untouched.
        let small = vec![ChatMessage::user("hello")];
        let (out, _) = trim_for_request(&small, 2048, 256, "sys", None, 0, VisionModel::Qwen35);
        assert_eq!(out[0].content, "hello");
    }

    #[test]
    fn trim_for_request_caps_huge_tool_outputs() {
        let msgs = vec![
            ChatMessage::user("read it"),
            ChatMessage::tool("c1", "x".repeat(50_000)),
        ];
        let (out, _) = trim_for_request(&msgs, 2048, 256, "sys", None, 0, VisionModel::Qwen35);
        let tool = out.iter().find(|m| m.role == Role::Tool).unwrap();
        assert!(tool.content.chars().count() <= 12_000);
        assert!(tool.content.ends_with("[tool output truncated to fit the context window]"));
    }

    #[test]
    fn stale_images_are_not_resent_but_current_image_is() {
        let img = |tag: &str| ImageAttachment {
            mime: "image/jpeg".into(),
            data_b64: tag.into(),
            width: 1600,
            height: 1000,
            label: Some(tag.into()),
        };
        let msgs = vec![
            ChatMessage::user("look").with_images(vec![img("old.png")]),
            ChatMessage::assistant("I see it."),
            ChatMessage::user("now this").with_images(vec![img("new.png")]),
        ];
        let (out, _) = trim_for_request(&msgs, 8192, 640, "sys", None, 1024, VisionModel::Qwen35);
        assert!(out[0].images.is_empty(), "stale image must be dropped from the API copy");
        assert!(out[0].content.contains("[earlier image omitted]"));
        assert_eq!(out[2].images.len(), 1, "current-turn image stays");
        assert_eq!(out[2].images[0].data_b64, "new.png");
        // The stored conversation keeps its attachments.
        assert_eq!(msgs[0].images.len(), 1);
    }

    #[test]
    fn history_cap_bounds_prior_turns() {
        let mut msgs = Vec::new();
        for i in 0..30 {
            msgs.push(ChatMessage::user(format!("question {i} {}", "detail ".repeat(20))));
            msgs.push(ChatMessage::assistant(format!("answer {i} {}", "more ".repeat(20))));
        }
        let (unbounded, _) = trim_for_request(&msgs, 32768, 256, "sys", None, 0, VisionModel::Qwen35);
        let (capped, _) = trim_for_request(&msgs, 32768, 256, "sys", None, 300, VisionModel::Qwen35);
        assert!(unbounded.len() > capped.len());
        assert_eq!(capped.last().unwrap().content, msgs.last().unwrap().content);
        // Prior conversation (everything before the newest user message) is
        // capped at 300; the newest exchange itself is kept whole.
        let last_user = capped.iter().rposition(|m| m.role == Role::User).unwrap();
        let prior = capped[..last_user].to_vec();
        assert!(estimate_messages_tokens(&prior, VisionModel::Qwen35) <= 300);
    }

    #[test]
    fn current_image_tokens_do_not_eat_the_history_cap() {
        let img = ImageAttachment {
            mime: "image/jpeg".into(),
            data_b64: "AAAA".into(),
            width: 2560,
            height: 1600,
            label: None,
        };
        let msgs = vec![
            ChatMessage::user("earlier question"),
            ChatMessage::assistant("earlier answer"),
            ChatMessage::user("look at this").with_images(vec![img]),
        ];
        // 2560x1600 is ~4002 image tokens; with context 32768 the 1024-token
        // history cap must still leave room for the earlier exchange.
        let (out, _) = trim_for_request(&msgs, 32768, 640, "sys", None, 1024, VisionModel::Qwen35);
        assert_eq!(out.len(), 3, "earlier exchange stays under the history cap");
        assert_eq!(out[2].images.len(), 1);
    }

    #[test]
    fn schema_token_estimate_is_tighter_than_prose_ratio() {
        let tools = crate::tools::specs();
        let text = serde_json::to_string(&tools).unwrap();
        let plain = estimate_tokens_text(&text);
        let schema = estimate_tools_tokens(&tools);
        assert!(schema > plain, "JSON punctuation must cost more: {schema} vs {plain}");
        let ratio = schema as f64 / plain as f64;
        assert!(ratio > 1.2 && ratio < 1.45, "calibrated ratio unexpected: {ratio}");
    }

    #[test]
    fn section_estimate_counts_live_time_in_user_only() {
        let msgs = vec![ChatMessage::user("hello")];
        let time_line = "Current date/time: 2026-12-28 03:00 (Monday, UTC+00:00)";
        let e = estimate_sections("sys prompt", None, &msgs, time_line, VisionModel::Qwen35);
        assert_eq!(e.live_time_chars, time_line.chars().count());
        assert!(e.user_tokens > estimate_tokens_text("hello"));
        assert_eq!(e.history_tokens, 0);
        assert!(e.total_est_tokens >= e.system_tokens + e.user_tokens);
    }

    #[test]
    fn notice_is_separated_from_answer_text_on_its_own_line() {
        let notice = tool_round_limit_notice(12);
        assert_eq!(notice, "Stopped after 12 tool rounds.");
        let answer = "The force acts along the block's diagonal.";
        let composed = compose_with_notice(answer, Some(&notice));
        assert_eq!(
            composed,
            "The force acts along the block's diagonal.\n\nStopped after 12 tool rounds."
        );
        assert!(!composed.contains(&format!("{answer}{notice}")), "notice must not be glued to the answer");
        assert_eq!(compose_with_notice("", Some(&notice)), notice);
        assert_eq!(compose_with_notice(answer, None), answer);
        let early = repeated_tool_failure_notice("open_path", 3);
        assert!(early.contains("3 identical failures"));
        assert!(early.contains("open_path"));
        assert!(compose_with_notice("partial", Some(&early)).starts_with("partial\n\n"));
    }
}
