//! Zero-GUI headless benchmark runner (`--bench`).
//!
//! The runner executes JSONL benchmark cases through the same portable harness
//! functions the GUI uses: system-prompt construction, tool-tier schema
//! selection, thinking toggle + effective temperature, request templating and
//! serialization, SSE stream parsing, plaintext tool-call recovery, routing
//! meta-tool interception, the tool-round budget and the local sliding log.
//!
//! Tool dispatch is **dry-run** in bench mode: calls are never executed, and a
//! deterministic mock result (configured per case in `mock_tool_results`, or a
//! generated `[dry-run]` line otherwise) is fed back so multi-round tool loops
//! can be exercised without side effects.
//!
//! One JSON object is written per case run (JSONL). The fields describe the
//! last request in the run plus aggregates over the whole run:
//!
//! * `ttft_ms` — time to first token of the first request.
//! * `total_ms` — wall time of the whole run (gate, requests, dry-run tools).
//! * `prompt_tokens`, `cached_tokens`, `completion_tokens` — sums over requests.
//! * `active_kv_tokens` — from the last request that reported it.
//! * `prefill_duration_s`, `decoding_duration_s` — sums over requests.
//! * `prefill_tps`, `decoding_tps` — speed from the last request that reported
//!   or derived one. When a backend omits usage timing, the figures are
//!   derived client-side from TTFT, total time and reported token counts.
//! * `role`, `model`, `think`, `temperature_sent`, `tool_tier`,
//!   `tools_sent_count`, `tool_names_sent`, `finish_reason`,
//!   `content_preview` — from the last request in the run.
//! * `structured_tool_calls` — every structured tool call emitted by the model
//!   in the run (raw, before routing-meta interception or recovery).
//! * `tool_names_called` — tools actually dispatched (dry-run) in the run.
//! * `plaintext_tool_leaks`, `plaintext_tool_leak_snippets`,
//!   `fallback_parser_triggered` — plaintext tool-call leakage in streamed
//!   content and whether Saccade's strict recovery parser accepted it.
//!
//! All server/model specifics (endpoint, model id, tool schemas, endpoints) come
//! from Saccade's config; nothing here is vendor- or host-specific.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::{
    self, ChatMessage, EscalationState, ImageAttachment, ToolCall, VisionModel,
    FINAL_SYNTHESIS_PROMPT,
};
use crate::config::{self, Config, SearchMode};
use crate::decision::{self, GateAction, ProbeCache, ToolTier};
use crate::escalation::{self, EscEvent, EscalationClient};
use crate::fastpath::RequestTemplate;
use crate::logging;
use crate::perf::TurnClock;
use crate::provider::{ChatParams, Provider, ProviderEvent, UsageMetrics};
use crate::stream::{self, TextUpdate};
use crate::tool_loop::{self, ToolLoopStep};
use crate::tool_tiers::{self, ToolTiers};
use crate::trace;

// ------------------------------------------------------------------ CLI

/// Which route the bench run forces for every case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForceRole {
    /// Bypass the decision gate and send every case to the primary backend.
    Primary,
    /// Bypass the decision gate and send every case to the escalation backend.
    Escalation,
    /// Run the configured routing decision gate for every case and follow it.
    Gate,
}

impl ForceRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Escalation => "escalation",
            Self::Gate => "gate",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "primary" => Ok(Self::Primary),
            "escalation" => Ok(Self::Escalation),
            "gate" => Ok(Self::Gate),
            other => Err(format!("invalid --force-role value `{other}` (expected primary, escalation or gate)")),
        }
    }
}

/// Parsed `--bench` command line. `repeat` is always >= 1.
#[derive(Clone, Debug, PartialEq)]
pub struct BenchCli {
    pub bench: PathBuf,
    pub out: Option<BufTarget>,
    pub force_role: ForceRole,
    pub think: Option<bool>,
    pub repeat: usize,
    pub cooldown_ms: u64,
    pub dry_run_tools: bool,
}

/// Output target is a plain path; kept as its own alias for readability.
pub type BufTarget = PathBuf;

impl BenchCli {
    pub fn default_for(bench: impl Into<PathBuf>) -> Self {
        Self {
            bench: bench.into(),
            out: None,
            force_role: ForceRole::Primary,
            think: None,
            repeat: 1,
            cooldown_ms: 0,
            dry_run_tools: true,
        }
    }
}

pub fn usage() -> &'static str {
    concat!(
        "Usage: saccade --bench <input.jsonl> [options]    (alias: --batch)\n",
        "\n",
        "Options:\n",
        "  --out <output.jsonl>            Telemetry JSONL path (default: stdout)\n",
        "  --force-role <primary|escalation|gate>\n",
        "                                  Route override (default: primary; gate runs the\n",
        "                                  configured decision gate and follows its answer)\n",
        "  --think <true|false>            Default thinking flag for cases without `think`\n",
        "  --repeat <N>                    Repeat each case N times (default: 1)\n",
        "  --cooldown-ms <ms>              Sleep between runs (default: 0)\n",
        "  --dry-run-tools                 Deterministic mock tool results, no side effects\n",
        "                                  (always on in bench mode; default: true)\n",
    )
}

fn parse_bool(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("invalid boolean `{other}` (expected true or false)")),
    }
}

/// Split `--flag=value` into `(flag, Some(value))`; a bare `--flag` yields
/// `(flag, None)`. Non-flag arguments return `(arg, None)`.
fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        if let Some((flag, val)) = arg.split_once('=') {
            return (flag, Some(val));
        }
    }
    (arg, None)
}

fn flag_value(args: &[String], i: &mut usize, inline: Option<&str>, flag: &str) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

/// Parse the benchmark CLI. Returns `Ok(None)` when `--bench` is not present
/// (the GUI path should run instead), `Err` on malformed arguments, and
/// `Ok(Some(cli))` when a benchmark run was requested.
pub fn parse_cli(args: &[String]) -> Result<Option<BenchCli>, String> {
    let bench_mode = args.iter().any(|a| {
        let (flag, _) = split_flag(a);
        flag == "--bench" || flag == "--batch"
    });
    if !bench_mode {
        return Ok(None);
    }
    let mut bench: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut force_role = ForceRole::Primary;
    let mut think: Option<bool> = None;
    let mut repeat: usize = 1;
    let mut cooldown_ms: u64 = 0;
    let mut dry_run_tools = true;

    let mut i = 0usize;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            f @ ("--bench" | "--batch") => {
                let v = flag_value(args, &mut i, inline, f)?;
                if v.trim().is_empty() {
                    return Err("--bench requires a non-empty input path".into());
                }
                bench = Some(PathBuf::from(v));
            }
            "--out" => {
                let v = flag_value(args, &mut i, inline, "--out")?;
                if v.trim().is_empty() {
                    return Err("--out requires a non-empty output path".into());
                }
                out = Some(PathBuf::from(v));
            }
            "--force-role" => {
                let v = flag_value(args, &mut i, inline, "--force-role")?;
                force_role = ForceRole::parse(&v)?;
            }
            "--think" => {
                let v = flag_value(args, &mut i, inline, "--think")?;
                think = Some(parse_bool(&v)?);
            }
            "--repeat" => {
                let v = flag_value(args, &mut i, inline, "--repeat")?;
                repeat = v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --repeat value `{v}` (expected a positive integer)"))?;
                if repeat == 0 {
                    return Err("--repeat must be at least 1".into());
                }
            }
            "--cooldown-ms" => {
                let v = flag_value(args, &mut i, inline, "--cooldown-ms")?;
                cooldown_ms = v
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --cooldown-ms value `{v}` (expected milliseconds)"))?;
            }
            "--dry-run-tools" => {
                dry_run_tools = true;
            }
            other => {
                return Err(format!("unknown or unexpected argument `{other}`"));
            }
        }
        i += 1;
    }
    let bench = bench.ok_or_else(|| "--bench <input.jsonl> is required".to_string())?;
    Ok(Some(BenchCli {
        bench,
        out,
        force_role,
        think,
        repeat,
        cooldown_ms,
        dry_run_tools,
    }))
}

// ------------------------------------------------------------------ Input cases

/// What a benchmark case expects from the run. An empty/absent `expect` means
/// only a transport/setup error can fail the case.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BenchExpect {
    /// Every name listed here must be among the tools actually dispatched.
    pub tool_names: Vec<String>,
    /// Fail the case when `name{...}` / `<|"|>` plaintext tool syntax appears
    /// in streamed content, even if the fallback parser recovered it.
    pub forbid_plaintext_tool: bool,
}

/// One JSONL benchmark case.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BenchCase {
    pub id: String,
    pub category: String,
    pub prompt: String,
    /// Optional per-case thinking flag (overrides `--think`).
    pub think: Option<bool>,
    /// `none` | `basic` | `full` (Saccade's existing tier builder).
    pub tool_tier: Option<String>,
    /// Optional local image paths, encoded with Saccade's attachment encoder.
    pub images: Vec<String>,
    /// Optional per-case tool-round cap (clamped to the configured cap).
    pub max_rounds: Option<usize>,
    /// Optional pre-seeded history, sent as-is before the new user prompt.
    pub messages: Vec<ChatMessage>,
    /// Deterministic mock tool results keyed by tool name.
    pub mock_tool_results: BTreeMap<String, String>,
    pub expect: Option<BenchExpect>,
}

/// Parse a JSONL benchmark file. Blank lines are skipped; line numbers in
/// errors are 1-based. Missing `id`/`category` values get deterministic
/// defaults so the minimal case (`{"prompt": "..."}`) is valid.
pub fn parse_cases(input: &str) -> Result<Vec<BenchCase>, String> {
    let mut cases = Vec::new();
    for (idx, raw) in input.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let mut case: BenchCase =
            serde_json::from_str(line).map_err(|e| format!("line {line_no}: invalid JSON: {e}"))?;
        if case.prompt.trim().is_empty() {
            return Err(format!("line {line_no}: `prompt` is required"));
        }
        if let Some(tier) = case.tool_tier.as_deref() {
            if parse_tier(tier).is_none() {
                return Err(format!(
                    "line {line_no}: invalid `tool_tier` `{tier}` (expected none, basic or full)"
                ));
            }
        }
        if case.max_rounds == Some(0) {
            return Err(format!("line {line_no}: `max_rounds` must be at least 1"));
        }
        for img in &case.images {
            if img.trim().is_empty() {
                return Err(format!("line {line_no}: empty image path"));
            }
        }
        if case.id.trim().is_empty() {
            case.id = format!("case_{:04}", cases.len() + 1);
        }
        if case.category.trim().is_empty() {
            case.category = "uncategorized".into();
        }
        cases.push(case);
    }
    if cases.is_empty() {
        return Err("no benchmark cases found in input".into());
    }
    Ok(cases)
}

pub fn parse_tier(s: &str) -> Option<ToolTier> {
    match s.trim().to_ascii_lowercase().as_str() {
        "none" => Some(ToolTier::None),
        "basic" => Some(ToolTier::Basic),
        "full" => Some(ToolTier::Full),
        _ => None,
    }
}

// ------------------------------------------------------------------ Dry-run tools

/// Deterministic dry-run tool result. Never calls a real tool, opens a window,
/// touches the filesystem or uses the network.
///
/// A case-provided `mock_tool_results[name]` wins verbatim; otherwise the
/// result is a stable `[dry-run]` line that echoes the tool name and arguments.
pub fn dry_run_tool_result(name: &str, args: &str, mock: &BTreeMap<String, String>) -> String {
    if let Some(result) = mock.get(name) {
        return result.clone();
    }
    let raw = args.trim();
    let shown = if raw.is_empty() { "{}" } else { raw };
    format!(
        "[dry-run] {name} completed with mock result (arguments: {shown}). No side effects were performed."
    )
}

// ------------------------------------------------------------------ Plaintext leak detection

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_snippet(s: &str) -> String {
    let collapsed = collapse_ws(s);
    collapsed.chars().take(120).collect()
}

/// Find plaintext tool-call syntax in streamed content: an advertised tool
/// name immediately followed by `{`, or the `<|"|>` placeholder token.
/// Snippets are short, single-line excerpts for telemetry.
pub fn detect_plaintext_tool_leaks(content: &str, specs: &[Value]) -> Vec<String> {
    let mut snippets: Vec<String> = Vec::new();
    let push = |snippets: &mut Vec<String>, start: usize| {
        if snippets.len() >= 8 {
            return;
        }
        let tail = &content[start..];
        let snip = clean_snippet(tail);
        if !snip.is_empty() && !snippets.iter().any(|s| s == &snip) {
            snippets.push(snip);
        }
    };
    for name in trace::tool_names_from_specs(specs) {
        if name.is_empty() {
            continue;
        }
        let mut from = 0usize;
        while let Some(rel) = content[from..].find(name.as_str()) {
            let idx = from + rel;
            let prev_word = content[..idx]
                .chars()
                .next_back()
                .map(|c| c.is_ascii_alphanumeric() || c == '_')
                .unwrap_or(false);
            let after = &content[idx + name.len()..];
            let rest = after.trim_start();
            if !prev_word && rest.starts_with('{') {
                push(&mut snippets, idx);
                break;
            }
            from = idx + name.len();
            if from >= content.len() {
                break;
            }
        }
    }
    if let Some(idx) = content.find("<|\"|>") {
        push(&mut snippets, idx);
    }
    snippets
}

/// Mirror of the GUI's fallback parser choice: exact whole-message JSON first,
/// then (when enabled) the strict plaintext `name{...}` parser.
pub fn recover_plaintext_call(content: &str, specs: &[Value], plaintext_fallback: bool) -> Option<ToolCall> {
    if content.trim().is_empty() {
        return None;
    }
    if let Some(call) = crate::fastpath::recover_text_tool_call(content, specs) {
        return Some(call);
    }
    if plaintext_fallback {
        crate::fastpath::recover_plaintext_tool_call(content, specs)
    } else {
        None
    }
}

// ------------------------------------------------------------------ Telemetry

/// One structured tool call as emitted by the model (raw arguments preserved).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StructuredToolCallTelemetry {
    pub name: String,
    /// True when the raw arguments string is empty or a JSON object.
    pub arguments_valid_json: bool,
    pub raw_args: String,
}

pub fn telemetry_for_structured_call(call: &ToolCall) -> StructuredToolCallTelemetry {
    let raw = call.function.arguments.clone();
    let trimmed = raw.trim();
    let valid = trimmed.is_empty()
        || matches!(serde_json::from_str::<Value>(trimmed), Ok(Value::Object(_)));
    StructuredToolCallTelemetry {
        name: call.function.name.clone(),
        arguments_valid_json: valid,
        raw_args: raw,
    }
}

/// One JSONL telemetry line per case run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BenchResult {
    pub id: String,
    pub category: String,
    pub run_index: usize,
    pub timestamp: String,
    pub role: String,
    pub model: String,
    pub response_model: Option<String>,
    pub model_match: Option<bool>,
    pub think: bool,
    pub temperature_sent: f32,
    pub tool_tier: String,
    pub tools_sent_count: usize,
    pub tool_names_sent: Vec<String>,
    pub ttft_ms: Option<f64>,
    pub total_ms: f64,
    pub prefill_duration_s: Option<f64>,
    pub decoding_duration_s: Option<f64>,
    pub prefill_tps: Option<f64>,
    pub decoding_tps: Option<f64>,
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub active_kv_tokens: Option<u64>,
    pub finish_reason: Option<String>,
    pub structured_tool_calls: Vec<StructuredToolCallTelemetry>,
    pub plaintext_tool_leaks: bool,
    pub plaintext_tool_leak_snippets: Vec<String>,
    pub fallback_parser_triggered: bool,
    pub http_status: Option<u16>,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
    pub tool_rounds: usize,
    pub content_preview: String,
    pub expect_pass: bool,
    pub failures: Vec<String>,
    // Additional diagnostics (stable keys, useful to scripts).
    pub request_count: usize,
    pub tool_names_called: Vec<String>,
    pub gate_action: Option<String>,
    pub dry_run_tools: bool,
    pub think_field_sent: Option<String>,
}

pub fn content_preview(content: &str) -> String {
    content.chars().take(300).collect()
}

/// Compare the run against the case's `expect` block (and treat a transport,
/// setup or loop-guard error as a failure even without an `expect`). Returns
/// `(expect_pass, failures)`.
pub fn evaluate_expect(
    expect: Option<&BenchExpect>,
    called_names: &[String],
    leak_snippets: &[String],
    request_error: Option<&str>,
) -> (bool, Vec<String>) {
    let mut failures: Vec<String> = Vec::new();
    if let Some(err) = request_error {
        failures.push(format!("request failed: {err}"));
    }
    if let Some(exp) = expect {
        for expected in &exp.tool_names {
            if !called_names.iter().any(|name| name == expected) {
                failures.push(format!("expected tool not called: {expected}"));
            }
        }
        if exp.forbid_plaintext_tool && !leak_snippets.is_empty() {
            let first = leak_snippets.first().map(|s| clean_snippet(s)).unwrap_or_default();
            failures.push(format!(
                "plaintext tool leak forbidden but detected ({} snippet(s)): {}",
                leak_snippets.len(),
                first
            ));
        }
    }
    (failures.is_empty(), failures)
}

/// Parse `HTTP <status>` out of a harness error message, when present.
pub fn parse_http_status(message: &str) -> Option<u16> {
    let idx = message.find("HTTP ")?;
    let rest = &message[idx + "HTTP ".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() == 3 {
        digits.parse::<u16>().ok()
    } else {
        None
    }
}

/// Redact common credential shapes and truncate to 300 characters for
/// telemetry. Error bodies are untrusted; never keep tokens or newlines.
pub fn redact_error_message(message: &str) -> String {
    let mut flat: String = message
        .chars()
        .map(|c| if c.is_control() || c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    for prefix in ["Bearer ", "bearer ", "Basic ", "basic "] {
        while let Some(idx) = flat.find(prefix) {
            let after = idx + prefix.len();
            let end = flat[after..]
                .find(char::is_whitespace)
                .map(|n| after + n)
                .unwrap_or(flat.len());
            flat.replace_range(after..end, "[redacted]");
        }
    }
    // Opaque key literals (e.g. `sk-...`) are replaced regardless of where they appear.
    let mut out = String::new();
    for token in flat.split(' ') {
        let redact = token.starts_with("sk-") && token.len() > 6;
        if redact {
            out.push_str("sk-[redacted]");
        } else {
            let lower = token.to_ascii_lowercase();
            let secret_kv = ["api_key=", "api-key=", "apikey=", "token=", "secret=", "password="]
                .iter()
                .any(|k| lower.contains(k) && token.split_once('=').map(|(_, v)| !v.is_empty()).unwrap_or(false));
            if secret_kv {
                if let Some((left, _)) = token.split_once('=') {
                    out.push_str(left);
                    out.push_str("=[redacted]");
                } else {
                    out.push_str(token);
                }
            } else {
                out.push_str(token);
            }
        }
        out.push(' ');
    }
    let collapsed = collapse_ws(&out);
    collapsed.chars().take(300).collect()
}

fn model_match(model: &str, response_model: Option<&str>) -> Option<bool> {
    let served = response_model.map(str::trim).filter(|s| !s.is_empty())?;
    Some(served == model.trim())
}

// ------------------------------------------------------------------ Request outcome

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BenchRole {
    Primary,
    Escalation,
}

impl BenchRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Escalation => "escalation",
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RequestOutcome {
    role: String,
    model: String,
    response_model: Option<String>,
    think: bool,
    temperature: f32,
    tool_tier: String,
    tools_sent: Vec<String>,
    ttft_ms: Option<f64>,
    total_ms: f64,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    active_kv_tokens: Option<u64>,
    prefill_duration_s: Option<f64>,
    decoding_duration_s: Option<f64>,
    prefill_tps: Option<f64>,
    decoding_tps: Option<f64>,
    finish_reason: Option<String>,
    content: String,
    reasoning: String,
    /// Raw structured tool calls emitted by the model.
    structured_calls: Vec<ToolCall>,
    /// Calls accepted by the fallback parser from plaintext content.
    recovered_calls: Vec<ToolCall>,
    /// Calls the harness should dispatch (after recovery and meta interception).
    tool_calls: Vec<ToolCall>,
    /// Assistant content to store in conversation history (cleared when a
    /// plaintext call was recovered, matching the GUI).
    history_content: String,
    think_field_sent: Option<String>,
    leak_snippets: Vec<String>,
    fallback_parser_triggered: bool,
    http_status: Option<u16>,
    error_kind: Option<String>,
    error_message: Option<String>,
    usage_raw: Option<UsageMetrics>,
    finished_seen: bool,
}

impl RequestOutcome {
    fn new(role: BenchRole, model: &str, think: bool, temperature: f32, tier: ToolTier) -> Self {
        Self {
            role: role.as_str().to_string(),
            model: model.trim().to_string(),
            think,
            temperature,
            tool_tier: match role {
                BenchRole::Primary => tier.as_str().to_string(),
                BenchRole::Escalation => "full".to_string(),
            },
            ..Default::default()
        }
    }
}

fn elapsed_ms(clock: &TurnClock) -> f64 {
    clock.elapsed_ms().map(|v| v as f64).unwrap_or(0.0)
}

fn mark_ttft(out: &mut RequestOutcome, clock: &TurnClock, text: &str) {
    if out.ttft_ms.is_none() && !text.is_empty() {
        out.ttft_ms = clock.elapsed_ms().map(|v| v as f64);
    }
}

fn apply_provider_event(ev: ProviderEvent, out: &mut RequestOutcome, clock: &TurnClock) {
    match ev {
        ProviderEvent::ContentDelta(t) => {
            mark_ttft(out, clock, &t);
            stream::apply(&mut out.content, TextUpdate::Delta(t));
        }
        ProviderEvent::ContentSnapshot(t) => {
            mark_ttft(out, clock, &t);
            stream::apply(&mut out.content, TextUpdate::Snapshot(t));
        }
        ProviderEvent::ReasoningDelta(t) => {
            mark_ttft(out, clock, &t);
            stream::apply(&mut out.reasoning, TextUpdate::Delta(t));
        }
        ProviderEvent::ReasoningSnapshot(t) => {
            mark_ttft(out, clock, &t);
            stream::apply(&mut out.reasoning, TextUpdate::Snapshot(t));
        }
        ProviderEvent::Finished {
            finish_reason,
            tool_calls,
            prompt_tokens,
            completion_tokens,
            usage,
            response_model,
        } => {
            out.finish_reason = finish_reason;
            out.structured_calls = tool_calls;
            out.prompt_tokens = prompt_tokens;
            out.completion_tokens = completion_tokens;
            out.usage_raw = usage.clone();
            if let Some(u) = usage {
                out.cached_tokens = u.cached_tokens;
                out.active_kv_tokens = u.active_kv_tokens;
                out.prefill_duration_s = u.prefill_duration_ttft;
                out.decoding_duration_s = u.decoding_duration;
                out.prefill_tps = u.prefill_speed_tps;
                out.decoding_tps = u.decoding_speed_tps;
            }
            out.response_model = response_model.filter(|s| !s.trim().is_empty());
            out.finished_seen = true;
        }
        ProviderEvent::Error { message } => {
            out.error_kind = Some("stream_error".into());
            out.error_message = Some(redact_error_message(&message));
        }
    }
}

fn apply_esc_event(ev: EscEvent, out: &mut RequestOutcome, clock: &TurnClock) {
    match ev {
        EscEvent::ContentDelta(t) => {
            mark_ttft(out, clock, &t);
            stream::apply(&mut out.content, TextUpdate::Delta(t));
        }
        EscEvent::ContentSnapshot(t) => {
            mark_ttft(out, clock, &t);
            stream::apply(&mut out.content, TextUpdate::Snapshot(t));
        }
        EscEvent::ReasoningDelta(t) => {
            mark_ttft(out, clock, &t);
            stream::apply(&mut out.reasoning, TextUpdate::Delta(t));
        }
        EscEvent::ReasoningSnapshot(t) => {
            mark_ttft(out, clock, &t);
            stream::apply(&mut out.reasoning, TextUpdate::Snapshot(t));
        }
        EscEvent::Finished {
            finish_reason,
            tool_calls,
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            ttft_ms,
            total_ms,
            response_model,
        } => {
            out.finish_reason = finish_reason;
            out.structured_calls = tool_calls;
            out.prompt_tokens = prompt_tokens;
            out.completion_tokens = completion_tokens;
            out.cached_tokens = cached_tokens;
            if ttft_ms.is_some() {
                out.ttft_ms = ttft_ms;
            }
            out.total_ms = total_ms;
            out.response_model = response_model.filter(|s| !s.trim().is_empty());
            out.finished_seen = true;
        }
        EscEvent::Error { kind, message } => {
            out.error_kind = Some(escalation::error_kind_label(kind).to_string());
            out.http_status = parse_http_status(&message);
            out.error_message = Some(redact_error_message(&message));
        }
    }
}

/// Fill missing timing/speed figures: reported backend usage wins; otherwise
/// (when the backend sent no usage block at all) derive client-side from
/// TTFT, total time and reported token counts.
fn derive_rates(out: &mut RequestOutcome) {
    if let Some(u) = &out.usage_raw {
        if out.cached_tokens.is_none() {
            out.cached_tokens = u.cached_tokens;
        }
        if out.active_kv_tokens.is_none() {
            out.active_kv_tokens = u.active_kv_tokens;
        }
        if out.prefill_duration_s.is_none() {
            out.prefill_duration_s = u.prefill_duration_ttft;
        }
        if out.decoding_duration_s.is_none() {
            out.decoding_duration_s = u.decoding_duration;
        }
        if out.prefill_tps.is_none() {
            out.prefill_tps = u.prefill_speed_tps;
        }
        if out.decoding_tps.is_none() {
            out.decoding_tps = u.decoding_speed_tps;
        }
        return;
    }
    if out.decoding_duration_s.is_none() {
        if let Some(ttft) = out.ttft_ms {
            if out.total_ms > ttft {
                out.decoding_duration_s = Some((out.total_ms - ttft) / 1000.0);
            }
        }
    }
    if out.decoding_tps.is_none() {
        if let (Some(tokens), Some(d)) = (out.completion_tokens, out.decoding_duration_s) {
            if d > 0.0 {
                out.decoding_tps = Some(tokens as f64 / d);
            }
        }
    }
    if out.prefill_duration_s.is_none() {
        if let Some(ttft) = out.ttft_ms {
            if ttft > 0.0 {
                out.prefill_duration_s = Some(ttft / 1000.0);
            }
        }
    }
    if out.prefill_tps.is_none() {
        if let (Some(tokens), Some(d)) = (out.prompt_tokens, out.prefill_duration_s) {
            if d > 0.0 {
                out.prefill_tps = Some(tokens as f64 / d);
            }
        }
    }
}

/// Post-process a primary request: plaintext leak detection, fallback parser
/// recovery (primary turns only, matching the GUI), and synthesis-turn call
/// suppression.
fn post_process_primary(
    out: &mut RequestOutcome,
    specs: &[Value],
    tools_enabled: bool,
    synthesis: bool,
    plaintext_fallback: bool,
) {
    out.leak_snippets = detect_plaintext_tool_leaks(&out.content, specs);
    if out.error_message.is_some() {
        out.tool_calls.clear();
        out.history_content = out.content.clone();
        return;
    }
    if synthesis {
        out.tool_calls.clear();
        out.history_content = out.content.clone();
        return;
    }
    if out.structured_calls.is_empty() && tools_enabled {
        if let Some(call) = recover_plaintext_call(&out.content, specs, plaintext_fallback) {
            out.fallback_parser_triggered = true;
            out.recovered_calls.push(call.clone());
            out.tool_calls = vec![call];
            out.history_content.clear();
            return;
        }
    }
    out.tool_calls = out.structured_calls.clone();
    out.history_content = out.content.clone();
}

/// Post-process an escalated request. The GUI does not run the plaintext
/// fallback parser on escalated turns, so neither does the bench; leak
/// detection still records plaintext tool syntax for diagnostics.
fn post_process_escalation(out: &mut RequestOutcome, specs: &[Value], synthesis: bool) {
    out.leak_snippets = detect_plaintext_tool_leaks(&out.content, specs);
    if out.error_message.is_some() || synthesis {
        out.tool_calls.clear();
        out.history_content = out.content.clone();
        return;
    }
    out.tool_calls = out.structured_calls.clone();
    out.history_content = out.content.clone();
}

// ------------------------------------------------------------------ Primary request builder

/// Everything produced by the shared primary harness for one request. Public
/// so unit tests can verify that the same prompt/tool/temperature functions
/// are used without a live backend.
#[derive(Clone, Debug)]
pub struct PrimaryBuild {
    pub body: Vec<u8>,
    pub system_prompt: String,
    pub trimmed: Vec<ChatMessage>,
    pub tool_specs: Option<Arc<Vec<Value>>>,
    pub tool_names_sent: Vec<String>,
    pub tools_enabled: bool,
    pub params: ChatParams,
    pub reasoning: bool,
    pub temperature: f32,
    pub tier: ToolTier,
    pub think_field_sent: Option<String>,
    pub sections_log: String,
    pub tools_log: Option<String>,
    pub sampling_log: String,
    pub outbound_log: String,
}

/// Build one primary request exactly like the GUI: the configured system
/// prompt plus the tools note/research addendum, the pre-built tool-tier blob,
/// `BackendConfig::thinking_request` + `effective_temperature`, context
/// trimming, vision geometry and the cached `RequestTemplate`.
pub fn build_primary_request(
    cfg: &Config,
    tiers: &ToolTiers,
    model: &str,
    messages: &[ChatMessage],
    tier: ToolTier,
    force_think: bool,
    synthesis: bool,
) -> Result<PrimaryBuild, String> {
    let b = &cfg.backends.primary;
    let tools_enabled = cfg.tools.enabled && !synthesis;
    let include_escalate = !synthesis && cfg.backends.escalation.enabled;
    let tool_specs: Option<Arc<Vec<Value>>> = if tools_enabled {
        Some(tiers.specs_for_turn(tier, include_escalate))
    } else {
        None
    };
    let (think_param, think_on, think_off, reasoning) = b.thinking_request(force_think);
    let temperature = b.effective_temperature(reasoning);
    let max_tokens = b.max_tokens;

    let mut history: Vec<ChatMessage> = messages.to_vec();
    if b.sanitize_tool_call_args {
        tool_tiers::sanitize_history(&mut history);
    }
    let mut system_prompt = chat::build_system_prompt(
        &cfg.system_prompt,
        tools_enabled,
        if tools_enabled { cfg.research.mode } else { SearchMode::Offline },
    );
    if synthesis {
        system_prompt.push_str("\n\n");
        system_prompt.push_str(FINAL_SYNTHESIS_PROMPT);
    }
    let vision = VisionModel::for_model(model, cfg.screenshot.image_max_tokens);
    let image_tokens = match vision {
        VisionModel::Gemma4 { budget } if cfg.screenshot.image_max_tokens > 0 => budget,
        _ => 0,
    };
    let (trimmed, _dropped) = chat::trim_for_request(
        &history,
        b.context_tokens,
        max_tokens,
        &system_prompt,
        tool_specs.as_deref().map(|v| v.as_slice()),
        cfg.history.max_tokens,
        vision,
    );
    let has_images = trimmed.iter().any(|m| !m.images.is_empty());
    let image_max_tokens = if has_images { image_tokens } else { 0 };
    let params = ChatParams {
        model: model.to_string(),
        temperature,
        max_tokens,
        reasoning_param: think_param.clone(),
        reasoning_on_value: think_on.clone(),
        reasoning_off_value: think_off.clone(),
        reasoning,
        tools: tools_enabled,
        image_max_tokens,
    };
    let template = RequestTemplate::new(&params, &system_prompt, tool_specs.as_deref().map(|v| v.as_slice()));

    let live_time = chat::local_time_line();
    let sections_log = chat::estimate_sections(
        &system_prompt,
        tool_specs.as_deref().map(|v| v.as_slice()),
        &trimmed,
        &live_time,
        vision,
    )
    .log_line();
    let tools_log = tool_specs.as_deref().map(|specs| {
        let parts: Vec<String> = chat::tool_breakdown(specs)
            .into_iter()
            .map(|(name, chars, tokens)| format!("{name}={chars}ch/{tokens}tok"))
            .collect();
        parts.join(", ")
    });
    let tool_names_sent: Vec<String> = tool_specs
        .as_deref()
        .map(|specs| trace::tool_names_from_specs(specs.as_slice()))
        .unwrap_or_default();

    let think_param_s = think_param.trim();
    let think_val = if reasoning { think_on.trim() } else { think_off.trim() };
    let think_sent = !think_param_s.is_empty() && template.has_reasoning_field(think_param_s);
    let think_field_sent = if think_sent {
        Some(format!("{think_param_s}={think_val}"))
    } else {
        None
    };
    let think_log = match &think_field_sent {
        Some(v) => v.clone(),
        None if think_param_s.is_empty() => "none".to_string(),
        None => format!(
            "absent({think_param_s} had no {} value)",
            if reasoning { "on" } else { "off" }
        ),
    };
    let configured_toggle = if think_param_s.is_empty() {
        "none".to_string()
    } else {
        format!("{think_param_s}/on={}/off={}", think_on.trim(), think_off.trim())
    };
    let vision_log = match vision {
        VisionModel::Qwen35 => "qwen35".to_string(),
        VisionModel::Gemma4 { budget } => format!("gemma4(budget={budget})"),
    };
    let sampling_log = format!(
        "request sampling: fields=[{}] tools={} think_field={} configured_toggle={} reasoning_on={} response_format=absent top_p=absent top_k=absent history_cap={} context_tokens={} screenshot_max_edge={} screenshot_max_pixels={} vision={} image_max_tokens={}",
        template.body_fields_summary(),
        tool_specs.as_ref().map(|t| t.len()).unwrap_or(0),
        think_log,
        configured_toggle,
        reasoning,
        cfg.history.max_tokens,
        b.context_tokens,
        cfg.screenshot.max_edge,
        cfg.screenshot.max_pixels,
        vision_log,
        if image_max_tokens > 0 {
            image_max_tokens.to_string()
        } else {
            "absent".to_string()
        }
    );
    let outbound_log = format!(
        "request outbound: {}",
        trace::outbound_summary_with_system(&system_prompt, &trimmed)
    );
    let body = template.build_bytes(&trimmed, &live_time)?;

    Ok(PrimaryBuild {
        body,
        system_prompt,
        trimmed,
        tool_specs,
        tool_names_sent,
        tools_enabled,
        params,
        reasoning,
        temperature,
        tier,
        think_field_sent,
        sections_log,
        tools_log,
        sampling_log,
        outbound_log,
    })
}

// ------------------------------------------------------------------ Runner

struct BenchRunner {
    cli: BenchCli,
    config: Config,
    tiers: Arc<ToolTiers>,
    provider: Provider,
    primary_model: String,
    esc_client: Option<EscalationClient>,
}

impl BenchRunner {
    async fn new(cli: BenchCli, config: Config) -> Result<Self, String> {
        let api_key = config.backends.primary.resolve_api_key();
        let provider = Provider::from_backend(&config.backends.primary, api_key)?;
        let mut primary_model = config.backends.primary.model.trim().to_string();
        if primary_model.is_empty() {
            match provider.list_models().await {
                Ok(list) => {
                    if let Some(first) = list.into_iter().find(|m| !m.trim().is_empty()) {
                        primary_model = first;
                    }
                }
                Err(e) => logging::warn(&format!("bench: model discovery failed: {e}")),
            }
        }
        let tools_enabled = config.tools.enabled;
        let mut all_specs: Vec<Value> = Vec::new();
        if tools_enabled {
            all_specs.extend(crate::tools::specs_for(&config.tools));
            if config.research.mode != SearchMode::Offline {
                all_specs.extend(crate::research::specs());
            }
        }
        let tiers = Arc::new(ToolTiers::build(
            &config.routing,
            &all_specs,
            tools_enabled,
            config.backends.escalation.enabled,
        ));
        let esc_cfg = config.backends.escalation.clone();
        let esc_client = if !esc_cfg.model.trim().is_empty() {
            match EscalationClient::new(&esc_cfg, escalation::resolve_api_key(&esc_cfg)) {
                Ok(c) => Some(c),
                Err(e) => {
                    logging::warn(&format!("bench: escalation client build failed: {e}"));
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            cli,
            config,
            tiers,
            provider,
            primary_model,
            esc_client,
        })
    }

    async fn run_primary_request(
        &self,
        messages: &[ChatMessage],
        tier: ToolTier,
        force_think: bool,
        synthesis: bool,
    ) -> RequestOutcome {
        let b = &self.config.backends.primary;
        let mut clock = TurnClock::default();
        clock.restart();
        let mut out = RequestOutcome::new(BenchRole::Primary, &self.primary_model, force_think, b.temperature, tier);
        let build = match build_primary_request(
            &self.config,
            &self.tiers,
            &self.primary_model,
            messages,
            tier,
            force_think,
            synthesis,
        ) {
            Ok(b) => b,
            Err(e) => {
                out.error_kind = Some("setup_error".into());
                out.error_message = Some(redact_error_message(&e));
                out.total_ms = elapsed_ms(&clock);
                return out;
            }
        };
        out.think = build.reasoning;
        out.temperature = build.temperature;
        out.tools_sent = build.tool_names_sent.clone();
        out.tool_tier = build.tier.as_str().to_string();
        out.think_field_sent = build.think_field_sent.clone();
        let sections_log = build.sections_log;
        let tools_log = build.tools_log;
        let sampling_log = build.sampling_log;
        let outbound_log = build.outbound_log;
        let tool_specs = build.tool_specs;
        let tools_enabled = build.tools_enabled;
        let body = build.body;

        logging::info(&format!(
            "bench request: role=primary model={} tier={} think={} synthesis={} tools={}",
            if self.primary_model.is_empty() { "-" } else { self.primary_model.as_str() },
            tier.as_str(),
            build.reasoning,
            synthesis,
            out.tools_sent.len()
        ));
        logging::info(&format!("request sections: {sections_log}"));
        if let Some(t) = &tools_log {
            logging::info(&format!("request tools: {t}"));
        }
        logging::info(&sampling_log);
        logging::info(&outbound_log);

        let sent = Arc::new(OnceLock::new());
        match self.provider.post_chat_bytes_timed(body, sent).await {
            Ok(resp) => {
                self.provider
                    .consume_stream(resp, |ev| apply_provider_event(ev, &mut out, &clock))
                    .await;
            }
            Err(message) => {
                let status = parse_http_status(&message);
                out.http_status = status;
                out.error_kind = Some(if status.is_some() { "http_error".into() } else { "transport_error".into() });
                out.error_message = Some(redact_error_message(&message));
            }
        }
        out.total_ms = elapsed_ms(&clock);
        if let Some(u) = &out.usage_raw {
            logging::info(&u.log_line());
        }
        let specs_slice: &[Value] = tool_specs.as_deref().map(|v| v.as_slice()).unwrap_or(&[]);
        post_process_primary(
            &mut out,
            specs_slice,
            tools_enabled,
            synthesis,
            self.config.tools.plaintext_tool_fallback,
        );
        derive_rates(&mut out);
        out
    }

    async fn run_escalation_request(
        &self,
        messages: &[ChatMessage],
        force_think: bool,
        synthesis: bool,
        esc_state: &mut EscalationState,
    ) -> RequestOutcome {
        let esc_cfg = &self.config.backends.escalation;
        let mut clock = TurnClock::default();
        clock.restart();
        let mut out = RequestOutcome::new(
            BenchRole::Escalation,
            &esc_cfg.model,
            force_think,
            esc_cfg.temperature,
            ToolTier::Full,
        );
        if esc_cfg.model.trim().is_empty() {
            out.error_kind = Some("setup_error".into());
            out.error_message = Some("escalation model is not configured".into());
            out.total_ms = elapsed_ms(&clock);
            return out;
        }
        let Some(client) = &self.esc_client else {
            out.error_kind = Some("setup_error".into());
            out.error_message = Some("escalation client is unavailable".into());
            out.total_ms = elapsed_ms(&clock);
            return out;
        };
        let tools_enabled = self.config.tools.enabled && !synthesis;
        let all_specs: Option<Vec<Value>> = if tools_enabled {
            let mut specs = crate::tools::specs_for(&self.config.tools);
            if self.config.research.mode != SearchMode::Offline {
                specs.extend(crate::research::specs());
            }
            Some(specs)
        } else {
            None
        };
        let mut system_prompt = chat::build_system_prompt(
            &self.config.system_prompt,
            tools_enabled,
            if tools_enabled { self.config.research.mode } else { SearchMode::Offline },
        );
        if synthesis {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(FINAL_SYNTHESIS_PROMPT);
        }
        let today = escalation::today_date();
        let (current_date, effort) = escalation::pin_session(esc_state, esc_cfg, &today, None);
        let vision = VisionModel::for_model(&esc_cfg.model, self.config.screenshot.image_max_tokens);
        let pl = escalation::build_payload(
            esc_cfg,
            &effort,
            esc_cfg.max_tokens,
            current_date.as_deref(),
            messages,
            &system_prompt,
            all_specs.as_deref(),
            vision,
        );
        let esc_tools: Vec<Value> = pl
            .payload
            .get("tools")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        out.tools_sent = trace::tool_names_from_specs(&esc_tools);
        let host = escalation::host_of(&esc_cfg.base_url);
        logging::info(&format!(
            "bench request: role=escalation model={} synthesis={} tools={}",
            if esc_cfg.model.trim().is_empty() { "-" } else { esc_cfg.model.trim() },
            synthesis,
            out.tools_sent.len()
        ));
        logging::info(&escalation::log_outbound(esc_cfg, &pl));
        logging::info(&escalation::log_target(
            &host,
            &esc_cfg.model,
            &effort,
            esc_cfg.max_tokens,
            pl.tools_sent,
            escalation::count_image_parts(&pl.payload),
            pl.current_date.as_deref(),
        ));
        logging::info(&format!(
            "request outbound: {}",
            trace::outbound_summary_json(
                pl.payload
                    .get("messages")
                    .and_then(|v| v.as_array())
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]),
            )
        ));
        client
            .stream_chat(
                &pl.payload,
                Duration::from_millis(esc_cfg.first_token_timeout_ms.max(1)),
                Duration::from_millis(esc_cfg.request_timeout_ms.max(1)),
                |ev| apply_esc_event(ev, &mut out, &clock),
            )
            .await;
        if !out.finished_seen {
            out.total_ms = elapsed_ms(&clock);
        }
        post_process_escalation(&mut out, &esc_tools, synthesis);
        derive_rates(&mut out);
        if out.error_message.is_none() {
            let label = config::escalation_label(esc_cfg);
            logging::info(&escalation::log_finish(
                out.finish_reason.as_deref().unwrap_or("stop"),
                out.ttft_ms.unwrap_or(0.0),
                out.total_ms,
                out.prompt_tokens,
                out.cached_tokens,
                out.completion_tokens,
                out.tool_calls.len(),
                "none",
                "none",
                &label,
            ));
        }
        out
    }
}

// ------------------------------------------------------------------ Case execution

fn encode_case_images(case: &BenchCase, cfg: &Config) -> Result<Vec<ImageAttachment>, String> {
    let s = &cfg.screenshot;
    let mut out = Vec::new();
    for path in &case.images {
        let p = Path::new(path);
        let label = p.file_name().map(|n| n.to_string_lossy().to_string());
        let att = crate::attachments::encode_file(
            p,
            s.format,
            s.jpeg_quality,
            s.max_edge,
            s.max_pixels,
            label,
        )
        .map_err(|e| format!("image `{path}`: {e}"))?;
        out.push(att);
    }
    Ok(out)
}

fn add_opt(acc: &mut Option<u64>, v: Option<u64>) {
    if let Some(v) = v {
        *acc = Some(acc.unwrap_or(0).saturating_add(v));
    }
}

fn add_opt_f(acc: &mut Option<f64>, v: Option<f64>) {
    if let Some(v) = v {
        *acc = Some(acc.unwrap_or(0.0) + v.max(0.0));
    }
}

fn dedup_keep_order(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        if !out.iter().any(|x| x == &item) {
            out.push(item);
        }
    }
    out
}

#[derive(Default)]
struct TokenSums {
    prompt: Option<u64>,
    completion: Option<u64>,
    cached: Option<u64>,
}

#[derive(Default)]
struct DurationSums {
    prefill: Option<f64>,
    decoding: Option<f64>,
}

#[derive(Default)]
struct SpeedValues {
    prefill_tps: Option<f64>,
    decoding_tps: Option<f64>,
}

impl BenchRunner {
    async fn run_case(&self, case: &BenchCase, run_index: usize) -> BenchResult {
        let case_started = Instant::now();
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let requested_think = case.think.or(self.cli.think).unwrap_or(false);
        let case_tier = case.tool_tier.as_deref().and_then(parse_tier);

        let mut messages: Vec<ChatMessage> = case.messages.clone();
        let mut startup_error: Option<(String, String)> = None;
        match encode_case_images(case, &self.config) {
            Ok(images) => messages.push(ChatMessage::user(case.prompt.clone()).with_images(images)),
            Err(e) => startup_error = Some(("setup_error".into(), redact_error_message(&e))),
        }

        let mut role = match self.cli.force_role {
            ForceRole::Escalation => BenchRole::Escalation,
            _ => BenchRole::Primary,
        };
        let mut gate_action: Option<String> = None;
        let mut gate_tier: Option<ToolTier> = None;
        if startup_error.is_none() && self.cli.force_role == ForceRole::Gate {
            let mut cache = ProbeCache::default();
            let report = decision::run_gate(
                &self.config.routing.decision,
                &self.config.backends.escalation,
                &mut cache,
                &messages,
                false,
            )
            .await;
            logging::info(&decision::log_gate(&report));
            gate_action = Some(report.action.as_str().to_string());
            match report.action {
                GateAction::Escalate => {
                    role = BenchRole::Escalation;
                    gate_tier = Some(ToolTier::Full);
                }
                GateAction::Primary => {
                    role = BenchRole::Primary;
                    gate_tier = report.result.tool_tier;
                }
                GateAction::BreakerSkip | GateAction::DegradeFull => {
                    role = BenchRole::Primary;
                    gate_tier = Some(ToolTier::Full);
                }
            }
        }
        let mut tier = case_tier.or(gate_tier).unwrap_or(ToolTier::Full);
        let cap = self.config.tools.max_tool_rounds.max(1);
        let max_rounds = case.max_rounds.map(|n| n.clamp(1, cap)).unwrap_or(cap);
        let max_guard = max_rounds + self.config.routing.max_tier_upgrades_per_turn as usize + 5;

        let mut esc_state = EscalationState::default();
        let mut synthesis = false;
        let mut tool_rounds = 0usize;
        let mut tier_upgrades_used = 0u32;
        let mut escalation_attempted = false;
        let mut request_count = 0usize;
        let mut structured_telemetry: Vec<StructuredToolCallTelemetry> = Vec::new();
        let mut executed_names: Vec<String> = Vec::new();
        let mut leak_snippets: Vec<String> = Vec::new();
        let mut fallback_any = false;
        let mut first_error: Option<(Option<u16>, String, String)> = None;
        let mut last: Option<RequestOutcome> = None;
        let mut sums = TokenSums::default();
        let mut durations = DurationSums::default();
        let mut speeds = SpeedValues::default();
        let mut first_ttft: Option<f64> = None;
        let mut guard = 0usize;
        let mut guard_hit = false;

        loop {
            if startup_error.is_some() {
                break;
            }
            if guard >= max_guard {
                guard_hit = true;
                break;
            }
            guard += 1;

            let outcome = if role == BenchRole::Primary {
                self.run_primary_request(&messages, tier, requested_think, synthesis)
                    .await
            } else {
                self.run_escalation_request(&messages, requested_think, synthesis, &mut esc_state)
                    .await
            };
            request_count += 1;

            add_opt(&mut sums.prompt, outcome.prompt_tokens);
            add_opt(&mut sums.completion, outcome.completion_tokens);
            add_opt(&mut sums.cached, outcome.cached_tokens);
            add_opt_f(&mut durations.prefill, outcome.prefill_duration_s);
            add_opt_f(&mut durations.decoding, outcome.decoding_duration_s);
            if outcome.prefill_tps.is_some() {
                speeds.prefill_tps = outcome.prefill_tps;
            }
            if outcome.decoding_tps.is_some() {
                speeds.decoding_tps = outcome.decoding_tps;
            }
            if first_ttft.is_none() {
                first_ttft = outcome.ttft_ms;
            }
            for call in &outcome.structured_calls {
                structured_telemetry.push(telemetry_for_structured_call(call));
            }
            leak_snippets.extend(outcome.leak_snippets.iter().cloned());
            fallback_any |= outcome.fallback_parser_triggered;
            if let (Some(kind), Some(msg)) = (outcome.error_kind.clone(), outcome.error_message.clone()) {
                if first_error.is_none() {
                    first_error = Some((outcome.http_status, kind, msg));
                }
            }
            let outcome = outcome;
            last = Some(outcome.clone());

            if outcome.error_message.is_some() {
                break;
            }
            if synthesis {
                // A synthesis request runs with tools omitted; stray tool calls are ignored.
                break;
            }

            let mut calls: Vec<ToolCall> = outcome.tool_calls.clone();

            // Routing meta-tools: consumed before normal tool dispatch (no
            // synthetic tool result is sent back).
            if role == BenchRole::Primary {
                if let Some((want, why)) = tool_tiers::intercept_request_more_tools(&mut calls) {
                    let max_up = self.config.routing.max_tier_upgrades_per_turn;
                    if ToolTiers::is_upgrade(tier, want) && tier_upgrades_used < max_up {
                        tier_upgrades_used += 1;
                        logging::info(&format!(
                            "tier upgrade: from={} to={} used={} max={} reason={}",
                            tier.as_str(),
                            want.as_str(),
                            tier_upgrades_used,
                            max_up,
                            if why.is_empty() { "-" } else { why.as_str() }
                        ));
                        tier = want;
                        continue;
                    }
                    logging::info(&format!(
                        "tier upgrade ignored: from={} to={} used={} max={}",
                        tier.as_str(),
                        want.as_str(),
                        tier_upgrades_used,
                        max_up
                    ));
                }
                let allow_escalate = self.cli.force_role == ForceRole::Gate
                    && self.config.backends.escalation.enabled
                    && !escalation_attempted;
                match escalation::intercept_escalation_call(
                    &mut calls,
                    true,
                    allow_escalate,
                    escalation_attempted,
                ) {
                    escalation::EscalationIntercept::Trigger(reason) => {
                        escalation_attempted = true;
                        logging::info(&escalation::log_trigger("auto", &reason, false));
                        role = BenchRole::Escalation;
                        continue;
                    }
                    escalation::EscalationIntercept::Ignored
                    | escalation::EscalationIntercept::None => {}
                }
            } else {
                let allow_return = self.cli.force_role == ForceRole::Gate
                    && self.config.backends.escalation.supports_return_to_primary_tool
                    && !escalation_attempted;
                match escalation::intercept_return_call(&mut calls, true, allow_return) {
                    escalation::ReturnIntercept::Return(reason) => {
                        escalation_attempted = true;
                        tier = ToolTier::Full;
                        logging::info(&escalation::log_trigger("return_to_primary", &reason, false));
                        role = BenchRole::Primary;
                        continue;
                    }
                    escalation::ReturnIntercept::Ignored | escalation::ReturnIntercept::None => {}
                }
                // Stray escalation calls on an escalated turn are dropped.
                let _ = escalation::intercept_escalation_call(&mut calls, false, false, true);
            }

            if calls.is_empty() {
                break;
            }
            if tool_rounds >= max_rounds {
                synthesis = true;
                continue;
            }

            let mut assistant = ChatMessage::assistant(outcome.history_content.clone());
            assistant.tool_calls = calls.clone();
            messages.push(assistant);
            for call in &calls {
                executed_names.push(call.function.name.clone());
                let result = dry_run_tool_result(
                    &call.function.name,
                    &call.function.arguments,
                    &case.mock_tool_results,
                );
                messages.push(ChatMessage::tool(call.id.clone(), result));
            }
            tool_rounds += 1;
            logging::info(&format!(
                "bench tool round: round={} tools={}",
                tool_rounds,
                calls
                    .iter()
                    .map(|c| c.function.name.as_str())
                    .collect::<Vec<_>>()
                    .join("+")
            ));
            match tool_loop::after_tool_queue_empty(tool_rounds, max_rounds, synthesis) {
                ToolLoopStep::ContinueWithTools => {}
                ToolLoopStep::FinalSynthesis => {
                    synthesis = true;
                    logging::info(&format!(
                        "tool_loop: final synthesis after {tool_rounds} rounds (max={max_rounds})"
                    ));
                }
                ToolLoopStep::Finish => break,
            }
        }

        if let Some((kind, msg)) = startup_error {
            if first_error.is_none() {
                first_error = Some((None, kind, msg));
            }
        }
        if guard_hit && first_error.is_none() {
            first_error = Some((
                None,
                "loop_guard".into(),
                format!("bench request guard reached ({max_guard} requests)"),
            ));
        }

        let last_outcome = match last {
            Some(o) => o,
            None => {
                let (model, temperature) = match role {
                    BenchRole::Primary => (
                        self.primary_model.clone(),
                        self.config.backends.primary.temperature,
                    ),
                    BenchRole::Escalation => (
                        self.config.backends.escalation.model.trim().to_string(),
                        self.config.backends.escalation.temperature,
                    ),
                };
                RequestOutcome::new(role, &model, requested_think, temperature, tier)
            }
        };

        let leaks = dedup_keep_order(leak_snippets);
        let error_ref = first_error
            .as_ref()
            .map(|(_, kind, msg)| format!("{kind}: {msg}"));
        let (expect_pass, failures) = evaluate_expect(
            case.expect.as_ref(),
            &executed_names,
            &leaks,
            error_ref.as_deref(),
        );
        let (http_status, error_kind, error_message) = match &first_error {
            Some((status, kind, msg)) => (*status, Some(kind.clone()), Some(msg.clone())),
            None => (None, None, None),
        };

        BenchResult {
            id: case.id.clone(),
            category: case.category.clone(),
            run_index,
            timestamp,
            role: last_outcome.role.clone(),
            model: last_outcome.model.clone(),
            response_model: last_outcome.response_model.clone(),
            model_match: model_match(&last_outcome.model, last_outcome.response_model.as_deref()),
            think: last_outcome.think,
            temperature_sent: last_outcome.temperature,
            tool_tier: last_outcome.tool_tier.clone(),
            tools_sent_count: last_outcome.tools_sent.len(),
            tool_names_sent: last_outcome.tools_sent.clone(),
            ttft_ms: first_ttft,
            total_ms: case_started.elapsed().as_secs_f64() * 1000.0,
            prefill_duration_s: durations.prefill,
            decoding_duration_s: durations.decoding,
            prefill_tps: speeds.prefill_tps,
            decoding_tps: speeds.decoding_tps,
            prompt_tokens: sums.prompt,
            cached_tokens: sums.cached,
            completion_tokens: sums.completion,
            active_kv_tokens: last_outcome.active_kv_tokens,
            finish_reason: last_outcome.finish_reason.clone(),
            structured_tool_calls: structured_telemetry,
            plaintext_tool_leaks: !leaks.is_empty(),
            plaintext_tool_leak_snippets: leaks,
            fallback_parser_triggered: fallback_any,
            http_status,
            error_kind,
            error_message,
            tool_rounds,
            content_preview: content_preview(&last_outcome.content),
            expect_pass,
            failures,
            request_count,
            tool_names_called: executed_names,
            gate_action,
            dry_run_tools: self.cli.dry_run_tools,
            think_field_sent: last_outcome.think_field_sent,
        }
    }
}

// ------------------------------------------------------------------ Entry point

fn say(msg: &str) {
    // Ignore write errors: a GUI-subsystem release binary may have no attached
    // console, and a diagnostic line must never panic a benchmark run.
    let _ = writeln!(std::io::stderr(), "{msg}");
}

async fn run_cases(cli: &BenchCli, config: Config, cases: Vec<BenchCase>) -> Result<String, String> {
    let runner = BenchRunner::new(cli.clone(), config).await?;
    let mut output: Box<dyn Write> = match &cli.out {
        Some(path) => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("create output directory {}: {e}", parent.display()))?;
                }
            }
            let file = std::fs::File::create(path)
                .map_err(|e| format!("create output file {}: {e}", path.display()))?;
            Box::new(std::io::BufWriter::new(file))
        }
        None => Box::new(std::io::BufWriter::new(std::io::stdout())),
    };
    let total_runs = cases.len().saturating_mul(cli.repeat);
    let mut emitted = 0usize;
    let mut passed = 0usize;
    for case in &cases {
        for run_index in 0..cli.repeat {
            let result = runner.run_case(case, run_index).await;
            if result.expect_pass {
                passed += 1;
            }
            let line = serde_json::to_string(&result)
                .map_err(|e| format!("serialize telemetry: {e}"))?;
            output
                .write_all(line.as_bytes())
                .and_then(|_| output.write_all(b"\n"))
                .and_then(|_| output.flush())
                .map_err(|e| format!("write output JSONL: {e}"))?;
            emitted += 1;
            if cli.cooldown_ms > 0 && emitted < total_runs {
                tokio::time::sleep(Duration::from_millis(cli.cooldown_ms)).await;
            }
        }
    }
    let target = match &cli.out {
        Some(p) => format!("output={}", p.display()),
        None => "output=stdout".to_string(),
    };
    Ok(format!("bench: {emitted} runs, {passed} expect_pass, {target}"))
}

fn execute_bench(cli: &BenchCli) -> Result<String, String> {
    let input = std::fs::read_to_string(&cli.bench)
        .map_err(|e| format!("cannot read {}: {e}", cli.bench.display()))?;
    let cases = parse_cases(&input)?;
    let (cfg, warn) = Config::load(&config::config_path());
    if let Some(w) = warn {
        return Err(format!("config load failed: {w}"));
    }
    logging::init(
        config::log_dir(),
        cfg.logging.enabled,
        cfg.logging.max_bytes,
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    rt.block_on(run_cases(cli, cfg, cases))
}

/// Run a `--bench` invocation when the process arguments request one. Returns
/// `None` when `--bench` is absent (the GUI should start normally), otherwise
/// the process exit code: 0 all cases finished, non-zero on bad arguments,
/// input parsing/config loading, or output failure. Per-case request or
/// expectation failures are recorded in telemetry and still exit 0.
pub fn run_from_env_if_requested() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let bench_requested = args.iter().any(|a| {
        let (flag, _) = split_flag(a);
        flag == "--bench" || flag == "--batch"
    });
    if !bench_requested {
        return None;
    }
    let cli = match parse_cli(&args) {
        Ok(Some(c)) => c,
        Ok(None) => return None,
        Err(e) => {
            say(&format!("bench: {e}\n{}", usage()));
            return Some(2);
        }
    };
    Some(match execute_bench(&cli) {
        Ok(summary) => {
            say(&summary);
            0
        }
        Err(e) => {
            say(&format!("bench: {e}"));
            1
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::Role;

    #[test]
    fn parses_minimal_and_full_jsonl_cases() {
        let input = r#"{"prompt":"What is 2+2?"}
{"id":"tool_capture_01","category":"tool_call","prompt":"help me with this email i'm writing on my screen","think":false,"tool_tier":"full","images":["shot1.png","shot2.jpg"],"max_rounds":3,"messages":[{"role":"user","content":"earlier"},{"role":"assistant","content":"earlier answer"}],"mock_tool_results":{"capture_screen":"Screen captured (mock): 1280x720 px."},"expect":{"tool_names":["capture_screen"],"forbid_plaintext_tool":true}}
"#;
        let cases = parse_cases(input).unwrap();
        assert_eq!(cases.len(), 2);
        let minimal = &cases[0];
        assert_eq!(minimal.id, "case_0001");
        assert_eq!(minimal.category, "uncategorized");
        assert_eq!(minimal.prompt, "What is 2+2?");
        assert!(minimal.think.is_none());
        assert!(minimal.tool_tier.is_none());
        assert!(minimal.messages.is_empty());
        assert!(minimal.expect.is_none());

        let full = &cases[1];
        assert_eq!(full.id, "tool_capture_01");
        assert_eq!(full.category, "tool_call");
        assert_eq!(full.prompt, "help me with this email i'm writing on my screen");
        assert_eq!(full.think, Some(false));
        assert_eq!(full.tool_tier.as_deref(), Some("full"));
        assert_eq!(full.images, vec!["shot1.png".to_string(), "shot2.jpg".to_string()]);
        assert_eq!(full.max_rounds, Some(3));
        assert_eq!(full.messages.len(), 2);
        assert_eq!(full.messages[0].role, Role::User);
        assert_eq!(full.messages[0].content, "earlier");
        assert_eq!(full.messages[1].role, Role::Assistant);
        assert_eq!(full.messages[1].content, "earlier answer");
        assert_eq!(
            full.mock_tool_results.get("capture_screen").map(String::as_str),
            Some("Screen captured (mock): 1280x720 px.")
        );
        let exp = full.expect.as_ref().expect("expect block");
        assert_eq!(exp.tool_names, vec!["capture_screen".to_string()]);
        assert!(exp.forbid_plaintext_tool);

        assert!(parse_cases("{\"prompt\":\"x\",\"tool_tier\":\"huge\"}").is_err());
        assert!(parse_cases("{}").is_err());
        assert!(parse_cases("").is_err());
        assert!(parse_cases("not json").is_err());
    }

    #[test]
    fn dry_run_mock_dispatch_is_deterministic_and_side_effect_free() {
        let mut mock = BTreeMap::new();
        mock.insert("capture_screen".to_string(), "mock screen: 64x64".to_string());
        let a1 = dry_run_tool_result("capture_screen", "{}", &mock);
        let a2 = dry_run_tool_result("capture_screen", "{}", &mock);
        assert_eq!(a1, a2);
        assert_eq!(a1, "mock screen: 64x64");

        let args = r#"{"text":"do not actually type this","replace":false,"submit":false}"#;
        let t1 = dry_run_tool_result("type_text", args, &mock);
        let t2 = dry_run_tool_result("type_text", args, &mock);
        assert_eq!(t1, t2);
        assert!(t1.starts_with("[dry-run] type_text"), "{t1}");
        assert!(t1.contains("do not actually type this"));

        // A side-effecting tool is never executed: a missing path still yields
        // the deterministic mock line instead of touching the filesystem.
        let p1 = dry_run_tool_result("open_path", "{\"path\":\"Z:/definitely/not/here\"}", &mock);
        let p2 = dry_run_tool_result("open_path", "{\"path\":\"Z:/definitely/not/here\"}", &mock);
        assert!(p1.starts_with("[dry-run] open_path"), "{p1}");
        assert_eq!(p1, p2);
        assert!(!p1.contains("Tool error"));
    }

    #[test]
    fn telemetry_serialization_and_expect_checks_plaintext_leak() {
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall {
                name: "capture_screen".into(),
                arguments: "{}".into(),
            },
        };
        let structured = telemetry_for_structured_call(&call);
        assert_eq!(structured.name, "capture_screen");
        assert!(structured.arguments_valid_json);
        let bad = telemetry_for_structured_call(&ToolCall {
            id: "c2".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall {
                name: "open_app".into(),
                arguments: "{broken".into(),
            },
        });
        assert!(!bad.arguments_valid_json);

        let result = BenchResult {
            id: "case_1".into(),
            category: "tool_call".into(),
            run_index: 0,
            timestamp: "2026-12-29T04:00:00.000Z".into(),
            role: "primary".into(),
            model: "mock-model".into(),
            response_model: Some("mock-model".into()),
            model_match: Some(true),
            think: false,
            temperature_sent: 0.0,
            tool_tier: "full".into(),
            tools_sent_count: 2,
            tool_names_sent: vec!["capture_screen".into()],
            ttft_ms: Some(12.5),
            total_ms: 210.0,
            prefill_duration_s: Some(0.01),
            decoding_duration_s: Some(0.2),
            prefill_tps: Some(1000.0),
            decoding_tps: Some(40.0),
            prompt_tokens: Some(128),
            cached_tokens: Some(0),
            completion_tokens: Some(8),
            active_kv_tokens: Some(128),
            finish_reason: Some("stop".into()),
            structured_tool_calls: vec![structured.clone()],
            plaintext_tool_leaks: true,
            plaintext_tool_leak_snippets: vec!["capture_screen{}".into()],
            fallback_parser_triggered: true,
            http_status: None,
            error_kind: None,
            error_message: None,
            tool_rounds: 0,
            content_preview: "capture_screen{}".into(),
            expect_pass: false,
            failures: vec!["plaintext tool leak forbidden but detected".into()],
            request_count: 1,
            tool_names_called: vec!["capture_screen".into()],
            gate_action: None,
            dry_run_tools: true,
            think_field_sent: None,
        };
        let line = serde_json::to_string(&result).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        for key in [
            "id", "category", "run_index", "timestamp", "role", "model", "response_model",
            "model_match", "think", "temperature_sent", "tool_tier", "tools_sent_count",
            "tool_names_sent", "ttft_ms", "total_ms", "prefill_duration_s", "decoding_duration_s",
            "prefill_tps", "decoding_tps", "prompt_tokens", "cached_tokens", "completion_tokens",
            "active_kv_tokens", "finish_reason", "structured_tool_calls", "plaintext_tool_leaks",
            "plaintext_tool_leak_snippets", "fallback_parser_triggered", "http_status", "error_kind",
            "error_message", "tool_rounds", "content_preview", "expect_pass", "failures",
        ] {
            assert!(v.get(key).is_some(), "missing telemetry key {key}");
        }
        assert_eq!(v["plaintext_tool_leaks"], Value::Bool(true));
        assert_eq!(v["structured_tool_calls"][0]["name"], "capture_screen");
        assert_eq!(v["structured_tool_calls"][0]["arguments_valid_json"], Value::Bool(true));
        let back: BenchResult = serde_json::from_str(&line).unwrap();
        assert_eq!(back, result);

        // Expect checking: a plaintext leak fails when forbidden.
        let expect = BenchExpect {
            tool_names: vec!["capture_screen".into()],
            forbid_plaintext_tool: true,
        };
        let called = vec!["capture_screen".to_string()];
        let (pass, failures) =
            evaluate_expect(Some(&expect), &called, &["capture_screen{}".to_string()], None);
        assert!(!pass, "plaintext leak must fail forbid_plaintext_tool");
        assert!(
            failures.iter().any(|f| f.contains("plaintext tool leak")),
            "{failures:?}"
        );
        let (pass, failures) = evaluate_expect(Some(&expect), &called, &[], None);
        assert!(pass);
        assert!(failures.is_empty());
        let (pass, failures) = evaluate_expect(Some(&expect), &[], &[], None);
        assert!(!pass);
        assert!(failures
            .iter()
            .any(|f| f.contains("expected tool not called: capture_screen")));

        // Detection and fallback recovery of plaintext tool syntax.
        let specs = crate::tools::specs_for(&crate::config::ToolsConfig::default());
        let snippets = detect_plaintext_tool_leaks("capture_screen{}", &specs);
        assert!(
            snippets.iter().any(|s| s.contains("capture_screen{")),
            "{snippets:?}"
        );
        let snippets2 = detect_plaintext_tool_leaks("open_app{name:<|\"|>mail<|\"|>}", &specs);
        assert!(snippets2.iter().any(|s| s.contains("<|\"|>")), "{snippets2:?}");
        assert!(detect_plaintext_tool_leaks("I used capture_screen for this.", &specs).is_empty());
        let recovered =
            recover_plaintext_call("capture_screen{}", &specs, true).expect("strict recovery");
        assert_eq!(recovered.function.name, "capture_screen");
        assert!(recover_plaintext_call("capture_screen{}", &specs, false).is_none());
    }

    #[test]
    fn cli_parses_bench_flags_and_defaults() {
        let args: Vec<String> = [
            "--bench", "cases.jsonl", "--out", "results.jsonl", "--force-role", "primary",
            "--think", "false", "--repeat", "3", "--cooldown-ms", "500", "--dry-run-tools",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let cli = parse_cli(&args).unwrap().unwrap();
        assert_eq!(cli.bench, PathBuf::from("cases.jsonl"));
        assert_eq!(cli.out, Some(PathBuf::from("results.jsonl")));
        assert_eq!(cli.force_role, ForceRole::Primary);
        assert_eq!(cli.think, Some(false));
        assert_eq!(cli.repeat, 3);
        assert_eq!(cli.cooldown_ms, 500);
        assert!(cli.dry_run_tools);

        let minimal: Vec<String> = ["--bench", "in.jsonl"].iter().map(|s| s.to_string()).collect();
        let c = parse_cli(&minimal).unwrap().unwrap();
        assert_eq!(c.force_role, ForceRole::Primary);
        assert_eq!(c.repeat, 1);
        assert!(c.out.is_none());
        assert!(c.dry_run_tools);
        let alias: Vec<String> = ["--batch", "in.jsonl"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_cli(&alias).unwrap().unwrap().bench, PathBuf::from("in.jsonl"));

        let eq: Vec<String> = ["--bench=in.jsonl", "--force-role=gate", "--think=true", "--repeat=2"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let c = parse_cli(&eq).unwrap().unwrap();
        assert_eq!(c.force_role, ForceRole::Gate);
        assert_eq!(c.think, Some(true));
        assert_eq!(c.repeat, 2);

        assert!(parse_cli(&["--bench".to_string(), "in.jsonl".to_string(), "--repeat".to_string(), "0".to_string()]).is_err());
        assert!(parse_cli(&["--bench".to_string(), "in.jsonl".to_string(), "--force-role".to_string(), "bogus".to_string()]).is_err());
        assert!(parse_cli(&["--out".to_string(), "x.jsonl".to_string()]).unwrap().is_none());
    }

    #[test]
    fn primary_request_uses_shared_harness_functions() {
        let mut cfg = Config::default();
        cfg.system_prompt = "SYSTEM BASE".into();
        cfg.backends.primary.model = "mock-model".into();
        cfg.backends.primary.thinking_param = Some("think".into());
        cfg.backends.primary.thinking_override = Some(false);
        cfg.backends.primary.temperature = 0.2;
        cfg.backends.primary.thinking_temperature = 0.9;
        cfg.backends.primary.max_tokens = 128;
        cfg.backends.primary.context_tokens = 4096;
        cfg.history.max_tokens = 1024;
        cfg.tools.enabled = true;
        cfg.research.mode = SearchMode::Offline;

        let specs = crate::tools::specs_for(&cfg.tools);
        let tiers = ToolTiers::build(&cfg.routing, &specs, true, cfg.backends.escalation.enabled);
        let messages = vec![ChatMessage::user("hello")];

        let off = build_primary_request(&cfg, &tiers, "mock-model", &messages, ToolTier::Basic, false, false)
            .expect("primary request");
        assert!(!off.reasoning);
        assert_eq!(off.temperature, cfg.backends.primary.effective_temperature(false));
        assert!((off.temperature - 0.2).abs() < 1e-6);
        let v: Value = serde_json::from_slice(&off.body).unwrap();
        assert_eq!(v["think"], Value::Bool(false));
        assert!((v["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-4);
        let expected_names = trace::tool_names_from_specs(
            tiers.specs_for_turn(ToolTier::Basic, cfg.backends.escalation.enabled).as_slice(),
        );
        assert_eq!(off.tool_names_sent, expected_names);
        assert_eq!(v["tools"].as_array().unwrap().len(), expected_names.len());
        let sys = v["messages"][0]["content"].as_str().unwrap();
        assert!(sys.starts_with("SYSTEM BASE"));
        assert!(sys.contains("TOOLS ARE ENABLED"));
        assert_eq!(sys, chat::build_system_prompt(&cfg.system_prompt, true, SearchMode::Offline));

        let on = build_primary_request(&cfg, &tiers, "mock-model", &messages, ToolTier::Full, true, false)
            .expect("thinking request");
        assert!(on.reasoning);
        assert_eq!(on.temperature, cfg.backends.primary.effective_temperature(true));
        assert!((on.temperature - 0.9).abs() < 1e-6);
        let vra: Value = serde_json::from_slice(&on.body).unwrap();
        assert_eq!(vra["think"], Value::Bool(true));
        assert!((vra["temperature"].as_f64().unwrap() - 0.9).abs() < 1e-4);
        assert_eq!(on.think_field_sent.as_deref(), Some("think=true"));
        assert_eq!(
            vra["tools"].as_array().unwrap().len(),
            tiers.specs_for_turn(ToolTier::Full, cfg.backends.escalation.enabled).len()
        );

        // Final synthesis: tools omitted and the synthesis prompt appended.
        let syn = build_primary_request(&cfg, &tiers, "mock-model", &messages, ToolTier::Full, false, true)
            .expect("synthesis request");
        let vs: Value = serde_json::from_slice(&syn.body).unwrap();
        assert!(vs.get("tools").is_none());
        assert!(vs.get("tool_choice").is_none());
        let sys = vs["messages"][0]["content"].as_str().unwrap();
        assert!(sys.contains("Do not request any more tools"));
        assert!(sys.contains("could not verify"));
    }

    fn sse_response(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    /// Minimal mock HTTP server that answers sequential requests with the
    /// supplied SSE bodies (Connection: close so each request gets its own accept).
    fn mock_sse_server(bodies: Vec<String>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for body in bodies {
                let Ok((mut sock, _)) = listener.accept() else { return };
                let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
                let mut request = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    match sock.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            request.extend_from_slice(&buf[..n]);
                            if request.ends_with(b"0\r\n\r\n") {
                                break;
                            }
                        }
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            break;
                        }
                        Err(_) => break,
                    }
                }
                let _ = sock.write_all(&sse_response(&body));
                let _ = sock.flush();
            }
        });
        (format!("http://{addr}/v1"), handle)
    }

    #[tokio::test]
    async fn run_case_executes_primary_tool_round_with_dry_run_and_telemetry() {
        let tool_round = concat!(
            "data: {\"model\":\"mock-model\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_mock_1\",\"type\":\"function\",\"function\":{\"name\":\"capture_screen\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"model\":\"mock-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":5,\"cached_tokens\":0,\"active_kv_tokens\":120,\"prefill_duration_ttft\":0.02,\"decoding_duration\":0.1,\"prefill_speed_tps\":6000.0,\"decoding_speed_tps\":50.0}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let final_answer = concat!(
            "data: {\"model\":\"mock-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"The mock screen is blank.\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"model\":\"mock-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":140,\"completion_tokens\":6,\"cached_tokens\":0,\"active_kv_tokens\":140}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let (base_url, handle) = mock_sse_server(vec![tool_round, final_answer]);

        let mut cfg = Config::default();
        cfg.system_prompt = "SYSTEM BASE".into();
        cfg.backends.primary.base_url = base_url;
        cfg.backends.primary.chat_path = "/chat/completions".into();
        cfg.backends.primary.model = "mock-model".into();
        cfg.backends.primary.max_tokens = 64;
        cfg.tools.enabled = true;
        cfg.research.mode = SearchMode::Offline;

        let cli = BenchCli::default_for("unused.jsonl");
        let runner = BenchRunner::new(cli, cfg).await.unwrap();
        let mut mock_results = BTreeMap::new();
        mock_results.insert(
            "capture_screen".to_string(),
            "Screen captured (mock): 64x64 px.".to_string(),
        );
        let case = BenchCase {
            id: "mock_tool_round".into(),
            category: "tool_call".into(),
            prompt: "show me what is on screen".into(),
            tool_tier: Some("full".into()),
            max_rounds: Some(3),
            mock_tool_results: mock_results,
            expect: Some(BenchExpect {
                tool_names: vec!["capture_screen".into()],
                forbid_plaintext_tool: true,
            }),
            ..Default::default()
        };
        let result = runner.run_case(&case, 0).await;
        let _ = handle.join();

        assert!(result.expect_pass, "{:?}", result.failures);
        assert!(result.failures.is_empty());
        assert_eq!(result.role, "primary");
        assert_eq!(result.model, "mock-model");
        assert_eq!(result.response_model.as_deref(), Some("mock-model"));
        assert_eq!(result.model_match, Some(true));
        assert_eq!(result.request_count, 2);
        assert_eq!(result.tool_rounds, 1);
        assert_eq!(result.tool_names_called, vec!["capture_screen".to_string()]);
        assert_eq!(result.structured_tool_calls.len(), 1);
        assert_eq!(result.structured_tool_calls[0].name, "capture_screen");
        assert!(result.structured_tool_calls[0].arguments_valid_json);
        assert!(!result.plaintext_tool_leaks);
        assert!(!result.fallback_parser_triggered);
        assert_eq!(result.prompt_tokens, Some(260));
        assert_eq!(result.completion_tokens, Some(11));
        assert_eq!(result.cached_tokens, Some(0));
        assert_eq!(result.active_kv_tokens, Some(140));
        assert_eq!(result.finish_reason.as_deref(), Some("stop"));
        assert_eq!(result.decoding_tps, Some(50.0));
        assert_eq!(result.prefill_tps, Some(6000.0));
        assert_eq!(result.content_preview, "The mock screen is blank.");
        assert_eq!(result.temperature_sent, 0.0);
        assert_eq!(result.tool_tier, "full");
        assert_eq!(result.think_field_sent, None);
        assert!(result.tools_sent_count > 0);
        assert!(result.ttft_ms.is_some());
        assert!(result.total_ms > 0.0);
        assert_eq!(result.error_kind, None);
        assert!(result.dry_run_tools);
    }
}
