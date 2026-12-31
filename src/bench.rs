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

use base64::Engine as _;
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
use crate::perf::{TurnClock, TurnPath, TurnTiming};
use crate::provider::{ChatParams, Provider, ProviderEvent, UsageMetrics, WireCapture};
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
    /// Optional run metadata JSON path (`--meta-out`).
    pub meta_out: Option<PathBuf>,
    /// Capture raw SSE payloads per run (`--capture-raw-sse` / `--sse-dir`).
    pub capture_raw_sse: bool,
    /// Directory for `run_<run_idx>_<id>.jsonl` raw SSE files.
    pub sse_dir: Option<PathBuf>,
    /// Base directory for relative `images` paths in cases (`--fixtures-dir`).
    pub fixtures_dir: Option<PathBuf>,
    /// Verbatim command-line arguments (minus argv[0]) for run_meta.json.
    pub raw_args: Vec<String>,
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
            meta_out: None,
            capture_raw_sse: false,
            sse_dir: None,
            fixtures_dir: None,
            raw_args: Vec::new(),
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
        "  --meta-out <run_meta.json>      Write run metadata (version, git SHA, redacted\n",
        "                                  config snapshot, CLI args, decision config)\n",
        "  --capture-raw-sse               Save each run's raw SSE events (requires --sse-dir)\n",
        "  --sse-dir <dir>                 Directory for run_<run_idx>_<id>.jsonl raw SSE files\n",
        "                                  (also implies --capture-raw-sse)\n",
        "  --fixtures-dir <dir>            Resolve relative `images` paths from this directory\n",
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
    let mut meta_out: Option<PathBuf> = None;
    let mut capture_raw_sse = false;
    let mut sse_dir: Option<PathBuf> = None;
    let mut fixtures_dir: Option<PathBuf> = None;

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
            "--meta-out" => {
                let v = flag_value(args, &mut i, inline, "--meta-out")?;
                if v.trim().is_empty() {
                    return Err("--meta-out requires a non-empty output path".into());
                }
                meta_out = Some(PathBuf::from(v));
            }
            "--capture-raw-sse" => {
                capture_raw_sse = match inline {
                    Some(v) => parse_bool(v)?,
                    None => true,
                };
            }
            "--sse-dir" => {
                let v = flag_value(args, &mut i, inline, "--sse-dir")?;
                if v.trim().is_empty() {
                    return Err("--sse-dir requires a non-empty directory path".into());
                }
                sse_dir = Some(PathBuf::from(v));
                capture_raw_sse = true;
            }
            "--fixtures-dir" => {
                let v = flag_value(args, &mut i, inline, "--fixtures-dir")?;
                if v.trim().is_empty() {
                    return Err("--fixtures-dir requires a non-empty directory path".into());
                }
                fixtures_dir = Some(PathBuf::from(v));
            }
            other => {
                return Err(format!("unknown or unexpected argument `{other}`"));
            }
        }
        i += 1;
    }
    if capture_raw_sse && sse_dir.is_none() {
        return Err("--capture-raw-sse requires --sse-dir <dir>".into());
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
        meta_out,
        capture_raw_sse,
        sse_dir,
        fixtures_dir,
        raw_args: args.to_vec(),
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
    /// Optional scheduling group. Cases with different groups run concurrently;
    /// cases in the same group (and all ungrouped cases) run sequentially in
    /// input order.
    pub concurrency_group: Option<String>,
    /// Optional pause in milliseconds before each run of this case.
    pub delay_ms: Option<u64>,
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

/// One image forwarded to the decision gate, reduced to audit metadata.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateImageDim {
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub sha256: String,
}

/// Nested routing-decision audit: gate inputs/outputs, thresholds and outcome.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecisionAudit {
    pub model: String,
    pub raw_state: Option<String>,
    pub raw_questions: Option<Value>,
    pub raw_response: Option<Value>,
    pub needs_escalation: Option<f32>,
    pub esc_thr: f32,
    pub full_prob: Option<f32>,
    pub full_thr: f32,
    pub tool_tier: Option<String>,
    pub initial_effort: Option<String>,
    pub action: Option<String>,
    pub routed_to_escalation: bool,
    pub gate_skip: Option<String>,
    pub images_attached: usize,
    pub images_sent: usize,
    pub gate_image_dims: Vec<GateImageDim>,
    pub latency_ms: Option<f64>,
    pub timeout_ms: u64,
    pub queued_ms: f64,
    pub err: Option<String>,
}

/// Timing figures for the whole run (first-token and per-phase timings).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BenchTimings {
    pub ttft_ms: Option<f64>,
    pub first_content_ms: Option<f64>,
    pub first_reasoning_ms: Option<f64>,
    pub total_ms: f64,
    pub prefill_duration_s: Option<f64>,
    pub decoding_duration_s: Option<f64>,
    pub prefill_tps: Option<f64>,
    pub decoding_tps: Option<f64>,
}

/// Nested usage block (same figures as the flat legacy fields plus backend
/// extras captured verbatim from the usage chunk).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageTelemetry {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub active_kv_tokens: Option<u64>,
    pub prefill_duration_s: Option<f64>,
    pub decoding_duration_s: Option<f64>,
    pub prefill_tps: Option<f64>,
    pub decoding_tps: Option<f64>,
    pub flm_prefix_cache: Option<Value>,
    pub dflash: Option<Value>,
}

/// Control-plane harness timings for one request (mirrors the GUI `perf turn:`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerfTurnTelemetry {
    pub path: String,
    pub model: String,
    pub think: Option<String>,
    pub harness_us: u64,
    pub schema_us: u64,
    pub state_us: u64,
    pub serialize_us: u64,
    pub sanitize_us: u64,
    pub other_us: u64,
    pub dns_cached: bool,
    pub warn: String,
    pub log_line: String,
}

impl PerfTurnTelemetry {
    fn from_timing(timing: &TurnTiming, path: TurnPath) -> Self {
        let warn = match timing.budget_overrun(path) {
            Some((what, _)) => format!("budget_exceeded:{what}"),
            None => "none".to_string(),
        };
        Self {
            path: path.as_str().to_string(),
            model: timing.routed_model.clone(),
            think: timing.think.clone(),
            harness_us: timing.total_ns() / crate::perf::NS_PER_US,
            schema_us: timing.schema_ns / crate::perf::NS_PER_US,
            state_us: timing.state_ns / crate::perf::NS_PER_US,
            serialize_us: timing.serialize_ns / crate::perf::NS_PER_US,
            sanitize_us: timing.sanitize_ns / crate::perf::NS_PER_US,
            other_us: timing.other_ns / crate::perf::NS_PER_US,
            dns_cached: timing.dns_cached,
            warn,
            log_line: timing.log_line(path),
        }
    }
}

/// One request put on the wire, with base64 image payloads reduced to
/// `<image sha256=... bytes=... dims=...>` placeholders.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutboundRequestTelemetry {
    pub index: usize,
    pub role: String,
    pub model: String,
    pub body_bytes: usize,
    pub http_status: Option<u16>,
    pub error_kind: Option<String>,
    pub payload: Value,
}

/// One entry in the tool-loop audit trail.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolLoopAuditEntry {
    pub request_index: usize,
    pub role: String,
    pub model: String,
    pub tool_tier: String,
    pub synthesis: bool,
    pub finish_reason: Option<String>,
    pub structured_tool_calls: usize,
    pub recovered_tool_calls: usize,
    pub plaintext_fallback_used: bool,
    pub plaintext_leak_snippets: usize,
    pub intercepted: Vec<String>,
    pub dispatched: Vec<String>,
    pub dispatched_count: usize,
    pub tool_rounds_after: usize,
    pub stage: String,
}

/// One JSONL telemetry line per case run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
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
    // ---- v3 schema additions (all legacy keys above remain unchanged) ----
    /// Alias of `run_index` (repeat index of this case).
    pub repeat_idx: usize,
    /// Full untruncated final answer content and concatenated reasoning.
    pub content: String,
    pub reasoning: String,
    /// Untruncated HTTP error body (API keys/bearer tokens redacted only).
    pub http_error_body: Option<String>,
    /// System prompt sent on the last request.
    pub system_prompt: String,
    /// Resolved local image paths attached to the case.
    pub image_paths: Vec<String>,
    /// Full conversation transcript (system + user/assistant/tool messages,
    /// including `reasoning_content` and `tool_calls`).
    pub full_messages: Vec<Value>,
    /// True when the strict plaintext tool-call fallback parser ran.
    pub plaintext_fallback_used: bool,
    /// Streamed content before plaintext parsing (when the fallback ran).
    pub raw_plaintext_before_parse: Option<String>,
    pub tool_loop_audit: Vec<ToolLoopAuditEntry>,
    pub outbound_requests: Vec<OutboundRequestTelemetry>,
    pub timings: BenchTimings,
    pub usage: UsageTelemetry,
    pub perf_turn: Option<PerfTurnTelemetry>,
    pub decision: DecisionAudit,
    pub hops: Vec<String>,
    pub fallback_reason: Option<String>,
    pub offline_reason: Option<String>,
    pub final_path: String,
    pub answered_by: String,
    pub final_model: String,
    pub raw_sse_path: Option<String>,
    pub raw_sse_event_count: Option<usize>,
}

pub fn content_preview(content: &str) -> String {
    content.chars().take(300).collect()
}

// ------------------------------------------------------------------ Audit helpers

/// Self-contained SHA-256 (hex) so the bench stays free of extra dependencies.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn secret_key_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.ends_with("_env") {
        return false;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .any(|w| {
            matches!(
                w,
                "key"
                    | "apikey"
                    | "token"
                    | "secret"
                    | "password"
                    | "passwd"
                    | "authorization"
                    | "credential"
                    | "credentials"
                    | "cookie"
                    | "bearer"
            )
        })
}

fn secret_string_prefix(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    (lower.starts_with("sk-") && s.len() > 6)
        || lower.starts_with("ghp_")
        || lower.starts_with("gho_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("xoxb-")
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_opaque_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '~')
}

fn secret_prefix_in_word(word: &str) -> Option<String> {
    let lower = word.to_ascii_lowercase();
    for pref in ["sk-", "ghp_", "gho_", "github_pat_", "xoxb-"] {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(pref) {
            let pos = from + rel;
            if word.is_char_boundary(pos)
                && (pos == 0
                    || !word[..pos]
                        .chars()
                        .next_back()
                        .map(|c| c.is_ascii_alphanumeric())
                        .unwrap_or(false))
            {
                let tail_chars = word[pos..].chars().count();
                let min_len = if pref.starts_with("sk-") { 6 } else { pref.chars().count() + 1 };
                if tail_chars > min_len {
                    return Some(format!("{}[redacted]", &word[..pos]));
                }
            }
            from = pos + pref.len();
            if from >= lower.len() {
                break;
            }
        }
    }
    None
}

/// Redact credential-shaped substrings (bearer tokens, opaque key literals,
/// `key=value` / `"key": "value"` secrets) while preserving every other
/// character unchanged — no truncation, no whitespace folding. Used for
/// `http_error_body`, raw config snapshot strings and logged CLI args.
pub fn redact_secret_tokens(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < len {
        let c = chars[i];
        let boundary = i == 0 || !is_word_char(chars[i - 1]);

        // Quoted key: `"api_key": "value"` / `'token': 'value'`.
        if c == '"' || c == '\'' {
            let quote = c;
            let mut endq = i + 1;
            while endq < len && chars[endq] != quote {
                endq += 1;
            }
            if endq < len {
                let name: String = chars[i + 1..endq].iter().collect();
                let mut j = endq + 1;
                while j < len && chars[j].is_whitespace() {
                    j += 1;
                }
                if j < len && (chars[j] == ':' || chars[j] == '=') && secret_key_name(&name) {
                    out.push(quote);
                    out.push_str(&name);
                    out.push(quote);
                    out.push(chars[j]);
                    let mut k = j + 1;
                    while k < len && chars[k].is_whitespace() {
                        out.push(chars[k]);
                        k += 1;
                    }
                    if k < len && (chars[k] == '"' || chars[k] == '\'') {
                        let vq = chars[k];
                        let mut m = k + 1;
                        while m < len && chars[m] != vq {
                            m += 1;
                        }
                        if m < len {
                            m += 1;
                        }
                        out.push(vq);
                        out.push_str("[redacted]");
                        out.push(vq);
                        i = m;
                    } else {
                        let mut m = k;
                        while m < len
                            && !chars[m].is_whitespace()
                            && !matches!(chars[m], ',' | '}' | ']' | ';' | '&')
                        {
                            m += 1;
                        }
                        out.push_str("[redacted]");
                        i = m;
                    }
                    continue;
                }
            }
        }

        // Agent-style tokens, bare keys and scheme prefixes inside a token run.
        if boundary && (c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            let mut j = i;
            while j < len && is_opaque_token_char(chars[j]) {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            let alpha: String = word.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
            if alpha.len() == word.len()
                && matches!(alpha.as_str(), "Bearer" | "bearer" | "BEARER" | "Basic" | "BASIC")
            {
                out.push_str(&word);
                let mut k = j;
                while k < len && chars[k].is_whitespace() {
                    out.push(chars[k]);
                    k += 1;
                }
                let mut m = k;
                while m < len
                    && !chars[m].is_whitespace()
                    && !matches!(chars[m], '"' | '\'' | ',' | '}' | ']' | ')' | ';')
                {
                    m += 1;
                }
                if m > k {
                    out.push_str("[redacted]");
                }
                i = m;
                continue;
            }
            let next = chars.get(j).copied();
            if matches!(next, Some('=') | Some(':')) && secret_key_name(&word) {
                out.push_str(&word);
                let sep = next.unwrap_or('=');
                out.push(sep);
                let mut k = j + 1;
                while k < len && chars[k].is_whitespace() {
                    out.push(chars[k]);
                    k += 1;
                }
                if k < len && (chars[k] == '"' || chars[k] == '\'') {
                    let vq = chars[k];
                    let mut m = k + 1;
                    while m < len && chars[m] != vq {
                        m += 1;
                    }
                    if m < len {
                        m += 1;
                    }
                    out.push(vq);
                    out.push_str("[redacted]");
                    out.push(vq);
                    i = m;
                } else {
                    let mut m = k;
                    while m < len
                        && !chars[m].is_whitespace()
                        && !matches!(chars[m], '&' | ',' | '"' | '\'' | '}' | ']' | ';')
                    {
                        m += 1;
                    }
                    let value: String = chars[k..m].iter().collect();
                    let scheme = matches!(
                        value.to_ascii_lowercase().as_str(),
                        "bearer" | "basic"
                    );
                    out.push_str("[redacted]");
                    if scheme {
                        let mut ws_end = m;
                        while ws_end < len && chars[ws_end].is_whitespace() {
                            ws_end += 1;
                        }
                        let mut t_end = ws_end;
                        while t_end < len
                            && !chars[t_end].is_whitespace()
                            && !matches!(chars[t_end], '&' | ',' | '"' | '\'' | '}' | ']' | ';')
                        {
                            t_end += 1;
                        }
                        if t_end > ws_end {
                            for wc in &chars[m..ws_end] {
                                out.push(*wc);
                            }
                            out.push_str("[redacted]");
                            m = t_end;
                        }
                    }
                    i = m;
                }
                continue;
            }
            if let Some(red) = secret_prefix_in_word(&word) {
                out.push_str(&red);
                i = j;
                continue;
            }
        }

        out.push(c);
        i += 1;
    }
    out
}

/// Recursively redact secret-named object fields and credential-shaped strings
/// in a JSON tree (used for the run_meta redacted config snapshot).
pub fn redact_json_secrets(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if secret_key_name(k) {
                    let redacted = if val.is_null() {
                        Value::Null
                    } else {
                        Value::String("[redacted]".into())
                    };
                    out.insert(k.clone(), redacted);
                } else {
                    out.insert(k.clone(), redact_json_secrets(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(redact_json_secrets).collect()),
        Value::String(s) => Value::String(redact_secret_tokens(s)),
        other => other.clone(),
    }
}

struct ImageAuditMeta {
    mime: String,
    width: u32,
    height: u32,
    bytes: usize,
    sha256: String,
    label: Option<String>,
}

fn image_bytes(im: &ImageAttachment) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(im.data_b64.trim())
        .unwrap_or_default()
}

fn image_audit_meta(im: &ImageAttachment) -> ImageAuditMeta {
    let bytes = image_bytes(im);
    ImageAuditMeta {
        mime: im.mime.clone(),
        width: im.width,
        height: im.height,
        bytes: bytes.len(),
        sha256: sha256_hex(&bytes),
        label: im.label.clone(),
    }
}

/// `<image sha256=... bytes=... dims=WxH>` placeholder used in outbound payloads.
pub fn image_placeholder(im: &ImageAttachment) -> String {
    let meta = image_audit_meta(im);
    format!(
        "<image sha256={} bytes={} dims={}x{}>",
        meta.sha256, meta.bytes, meta.width, meta.height
    )
}

fn outbound_image_map(messages: &[ChatMessage]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for m in messages {
        for im in &m.images {
            if !im.data_b64.trim().is_empty() {
                map.insert(im.data_url(), image_placeholder(im));
            }
        }
    }
    map
}

/// Deep-clone an outbound payload with every base64 image data URL replaced by
/// its `<image sha256=... bytes=... dims=...>` placeholder.
pub fn sanitize_outbound_payload(payload: &Value, images: &BTreeMap<String, String>) -> Value {
    match payload {
        Value::String(s) => {
            if let Some(p) = images.get(s) {
                Value::String(p.clone())
            } else if s.starts_with("data:image/") && s.contains(";base64,") {
                Value::String("<image data_url redacted>".into())
            } else {
                Value::String(s.clone())
            }
        }
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|v| sanitize_outbound_payload(v, images)).collect())
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), sanitize_outbound_payload(v, images));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn role_name(role: crate::chat::Role) -> &'static str {
    match role {
        crate::chat::Role::System => "system",
        crate::chat::Role::User => "user",
        crate::chat::Role::Assistant => "assistant",
        crate::chat::Role::Tool => "tool",
    }
}

/// Lossless conversation message view for `full_messages`: standard OpenAI
/// roles plus `reasoning_content`, `tool_calls`, `tool_call_id` and image
/// metadata (no base64).
pub fn message_to_full_json(m: &ChatMessage) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("role".into(), Value::String(role_name(m.role).into()));
    obj.insert("content".into(), Value::String(m.content.clone()));
    if let Some(r) = m.reasoning.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("reasoning_content".into(), Value::String(r.to_string()));
    }
    if !m.tool_calls.is_empty() {
        let calls: Vec<Value> = m
            .tool_calls
            .iter()
            .map(|tc| {
                serde_json::json!({
                    "id": tc.id,
                    "type": if tc.kind.is_empty() { "function" } else { tc.kind.as_str() },
                    "function": {"name": tc.function.name, "arguments": tc.function.arguments}
                })
            })
            .collect();
        obj.insert("tool_calls".into(), Value::Array(calls));
    }
    if let Some(id) = m.tool_call_id.as_deref() {
        obj.insert("tool_call_id".into(), Value::String(id.to_string()));
    }
    if !m.images.is_empty() {
        let imgs: Vec<Value> = m
            .images
            .iter()
            .map(|im| {
                let meta = image_audit_meta(im);
                serde_json::json!({
                    "mime": meta.mime,
                    "width": meta.width,
                    "height": meta.height,
                    "bytes": meta.bytes,
                    "sha256": meta.sha256,
                    "label": meta.label,
                })
            })
            .collect();
        obj.insert("images".into(), Value::Array(imgs));
    }
    if let Some(model) = m.model.as_deref() {
        obj.insert("model".into(), Value::String(model.to_string()));
    }
    if let Some(source) = m.source.as_deref() {
        obj.insert("source".into(), Value::String(source.to_string()));
    }
    if let Some(notice) = m.notice.as_deref() {
        obj.insert("notice".into(), Value::String(notice.to_string()));
    }
    Value::Object(obj)
}

pub fn full_messages_json(system_prompt: &str, messages: &[ChatMessage]) -> Vec<Value> {
    let mut out = Vec::new();
    if !system_prompt.trim().is_empty() {
        out.push(serde_json::json!({"role": "system", "content": system_prompt}));
    }
    for m in messages {
        out.push(message_to_full_json(m));
    }
    out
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
    first_content_ms: Option<f64>,
    first_reasoning_ms: Option<f64>,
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
    http_error_body: Option<String>,
    usage_raw: Option<UsageMetrics>,
    flm_prefix_cache: Option<Value>,
    dflash: Option<Value>,
    finished_seen: bool,
    system_prompt: String,
    outbound_payload: Option<Value>,
    outbound_body_bytes: usize,
    perf_turn: Option<PerfTurnTelemetry>,
    raw_sse: Vec<String>,
    raw_plaintext_before_parse: Option<String>,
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

fn mark_content(out: &mut RequestOutcome, clock: &TurnClock, text: &str) {
    if !text.is_empty() {
        if out.first_content_ms.is_none() {
            out.first_content_ms = clock.elapsed_ms().map(|v| v as f64);
        }
        mark_ttft(out, clock, text);
    }
}

fn mark_reasoning(out: &mut RequestOutcome, clock: &TurnClock, text: &str) {
    if !text.is_empty() {
        if out.first_reasoning_ms.is_none() {
            out.first_reasoning_ms = clock.elapsed_ms().map(|v| v as f64);
        }
        mark_ttft(out, clock, text);
    }
}

fn apply_provider_event(ev: ProviderEvent, out: &mut RequestOutcome, clock: &TurnClock) {
    match ev {
        ProviderEvent::ContentDelta(t) => {
            mark_content(out, clock, &t);
            stream::apply(&mut out.content, TextUpdate::Delta(t));
        }
        ProviderEvent::ContentSnapshot(t) => {
            mark_content(out, clock, &t);
            stream::apply(&mut out.content, TextUpdate::Snapshot(t));
        }
        ProviderEvent::ReasoningDelta(t) => {
            mark_reasoning(out, clock, &t);
            stream::apply(&mut out.reasoning, TextUpdate::Delta(t));
        }
        ProviderEvent::ReasoningSnapshot(t) => {
            mark_reasoning(out, clock, &t);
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
                out.flm_prefix_cache = u.flm_prefix_cache.clone();
                out.dflash = u.dflash.clone();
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
            mark_content(out, clock, &t);
            stream::apply(&mut out.content, TextUpdate::Delta(t));
        }
        EscEvent::ContentSnapshot(t) => {
            mark_content(out, clock, &t);
            stream::apply(&mut out.content, TextUpdate::Snapshot(t));
        }
        EscEvent::ReasoningDelta(t) => {
            mark_reasoning(out, clock, &t);
            stream::apply(&mut out.reasoning, TextUpdate::Delta(t));
        }
        EscEvent::ReasoningSnapshot(t) => {
            mark_reasoning(out, clock, &t);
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
        if out.flm_prefix_cache.is_none() {
            out.flm_prefix_cache = u.flm_prefix_cache.clone();
        }
        if out.dflash.is_none() {
            out.dflash = u.dflash.clone();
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
            out.raw_plaintext_before_parse = Some(out.content.clone());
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
    /// Tier specs plus every registered tool (plaintext recovery only).
    pub recovery_specs: Vec<Value>,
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
    /// Control-plane harness timing for this build (mirrors the GUI perf turn).
    pub perf: TurnTiming,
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
    let total_started = Instant::now();
    let mut perf = TurnTiming::default();
    let b = &cfg.backends.primary;
    let tools_enabled = cfg.tools.enabled && !synthesis;
    let include_escalate = !synthesis && cfg.backends.escalation.enabled;
    let t_schema = Instant::now();
    let tool_specs: Option<Arc<Vec<Value>>> = if tools_enabled {
        Some(tiers.specs_for_turn(tier, include_escalate))
    } else {
        None
    };
    let recovery_specs: Vec<Value> = if tools_enabled {
        tiers.recovery_specs(tier, include_escalate)
    } else {
        Vec::new()
    };
    perf.schema_ns = t_schema.elapsed().as_nanos().min(u64::MAX as u128) as u64;
    let (think_param, think_on, think_off, reasoning) = b.thinking_request(force_think);
    let temperature = b.effective_temperature(reasoning);
    let max_tokens = b.max_tokens;

    let mut history: Vec<ChatMessage> = messages.to_vec();
    if b.sanitize_tool_call_args {
        let t_san = Instant::now();
        tool_tiers::sanitize_history(&mut history);
        perf.sanitize_ns = t_san.elapsed().as_nanos().min(u64::MAX as u128) as u64;
    }
    // Mirror the GUI: the research addendum only when a research spec is in
    // this turn's tool list.
    let research_mode = if tool_specs
        .as_ref()
        .map(|specs| {
            specs.iter().any(|sp| {
                sp.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|n| n.as_str())
                    .map(crate::research::is_research_tool)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
    {
        cfg.research.mode
    } else {
        SearchMode::Offline
    };
    let mut system_prompt = chat::build_system_prompt(&cfg.system_prompt, tools_enabled, research_mode);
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
    let t_ser = Instant::now();
    let body = template.build_bytes(&trimmed, &live_time)?;
    perf.serialize_ns = t_ser.elapsed().as_nanos().min(u64::MAX as u128) as u64;
    let elapsed_ns = total_started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
    perf.other_ns = elapsed_ns
        .saturating_sub(perf.schema_ns)
        .saturating_sub(perf.serialize_ns)
        .saturating_sub(perf.sanitize_ns);
    perf.dns_cached = true;
    perf.routed_model = model.trim().to_string();
    perf.think = if think_sent {
        Some(format!("{think_param_s}={think_val}"))
    } else {
        None
    };

    Ok(PrimaryBuild {
        body,
        system_prompt,
        trimmed,
        tool_specs,
        recovery_specs,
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
        perf,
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
        capture_raw: bool,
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
        let build_reasoning = build.reasoning;
        out.temperature = build.temperature;
        out.tools_sent = build.tool_names_sent.clone();
        out.tool_tier = build.tier.as_str().to_string();
        out.think_field_sent = build.think_field_sent.clone();
        out.system_prompt = build.system_prompt.clone();
        out.perf_turn = Some(PerfTurnTelemetry::from_timing(&build.perf, TurnPath::Primary));
        let sections_log = build.sections_log;
        let tools_log = build.tools_log;
        let sampling_log = build.sampling_log;
        let outbound_log = build.outbound_log;
        let tool_specs = build.tool_specs;
        let recovery_specs = build.recovery_specs;
        let tools_enabled = build.tools_enabled;
        out.outbound_body_bytes = build.body.len();
        if let Ok(payload) = serde_json::from_slice::<Value>(&build.body) {
            let map = outbound_image_map(&build.trimmed);
            out.outbound_payload = Some(sanitize_outbound_payload(&payload, &map));
        }
        let body = build.body;

        logging::info(&format!(
            "bench request: role=primary model={} tier={} think={} synthesis={} tools={}",
            if self.primary_model.is_empty() { "-" } else { self.primary_model.as_str() },
            tier.as_str(),
            build_reasoning,
            synthesis,
            out.tools_sent.len()
        ));
        logging::info(&format!("request sections: {sections_log}"));
        if let Some(t) = &tools_log {
            logging::info(&format!("request tools: {t}"));
        }
        logging::info(&sampling_log);
        logging::info(&outbound_log);
        if let Some(perf) = &out.perf_turn {
            logging::info(&perf.log_line);
        }

        let sent = Arc::new(OnceLock::new());
        let mut capture = WireCapture::default();
        match self
            .provider
            .post_chat_bytes_timed_capture(body, sent, &mut capture)
            .await
        {
            Ok(resp) => {
                if capture_raw {
                    self.provider
                        .consume_stream_capture(
                            resp,
                            |ev| apply_provider_event(ev, &mut out, &clock),
                            &mut capture,
                        )
                        .await;
                } else {
                    self.provider
                        .consume_stream(resp, |ev| apply_provider_event(ev, &mut out, &clock))
                        .await;
                }
            }
            Err(message) => {
                let status = capture.http_status.or_else(|| parse_http_status(&message));
                out.http_status = status;
                out.error_kind = Some(if status.is_some() { "http_error".into() } else { "transport_error".into() });
                out.error_message = Some(redact_error_message(&message));
                out.http_error_body = capture
                    .http_error_body
                    .as_deref()
                    .map(redact_secret_tokens);
            }
        }
        if capture_raw {
            out.raw_sse = capture.raw_sse;
        }
        out.total_ms = elapsed_ms(&clock);
        if let Some(u) = &out.usage_raw {
            logging::info(&u.log_line());
        }
        let specs_slice: &[Value] = if recovery_specs.is_empty() {
            &[]
        } else {
            recovery_specs.as_slice()
        };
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
        capture_raw: bool,
    ) -> RequestOutcome {
        let started = Instant::now();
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
        let t_ser = Instant::now();
        let payload_bytes = serde_json::to_vec(&pl.payload).map(|b| b.len()).unwrap_or(0);
        let mut esc_perf = TurnTiming::default();
        esc_perf.serialize_ns = t_ser.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let elapsed_ns = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        esc_perf.other_ns = elapsed_ns.saturating_sub(esc_perf.serialize_ns);
        esc_perf.dns_cached = true;
        esc_perf.routed_model = esc_cfg.model.trim().to_string();
        out.perf_turn = Some(PerfTurnTelemetry::from_timing(&esc_perf, TurnPath::Escalation));
        out.system_prompt = system_prompt.clone();
        out.outbound_body_bytes = payload_bytes;
        let image_map = outbound_image_map(messages);
        out.outbound_payload = Some(sanitize_outbound_payload(&pl.payload, &image_map));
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
        if let Some(perf) = &out.perf_turn {
            logging::info(&perf.log_line);
        }
        let mut capture = WireCapture::default();
        client
            .stream_chat_capture(
                &pl.payload,
                Duration::from_millis(esc_cfg.first_token_timeout_ms.max(1)),
                Duration::from_millis(esc_cfg.request_timeout_ms.max(1)),
                |ev| apply_esc_event(ev, &mut out, &clock),
                &mut capture,
            )
            .await;
        if capture_raw {
            out.raw_sse = capture.raw_sse;
        }
        if out.error_message.is_some() {
            if out.http_status.is_none() {
                out.http_status = capture.http_status;
            }
            out.http_error_body = capture.http_error_body.as_deref().map(redact_secret_tokens);
        }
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

/// Resolve case image paths against `--fixtures-dir` when they are relative.
pub fn resolve_image_paths(case: &BenchCase, fixtures_dir: Option<&Path>) -> Vec<String> {
    case.images
        .iter()
        .map(|p| {
            let path = Path::new(p);
            match fixtures_dir {
                Some(dir) if !path.is_absolute() => dir.join(path).to_string_lossy().to_string(),
                _ => p.clone(),
            }
        })
        .collect()
}

fn encode_case_images(images: &[String], cfg: &Config) -> Result<Vec<ImageAttachment>, String> {
    let s = &cfg.screenshot;
    let mut out = Vec::new();
    for path in images {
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
        match self.run_case_at(case, run_index, 0.0).await {
            Ok(r) => r,
            Err(e) => {
                let mut r = BenchResult {
                    id: case.id.clone(),
                    category: case.category.clone(),
                    run_index,
                    repeat_idx: run_index,
                    ..BenchResult::default()
                };
                r.failures = vec![e.clone()];
                r.error_kind = Some("output_error".into());
                r.error_message = Some(e);
                r
            }
        }
    }

    async fn run_case_at(
        &self,
        case: &BenchCase,
        run_index: usize,
        queued_ms: f64,
    ) -> Result<BenchResult, String> {
        let case_started = Instant::now();
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let requested_think = case.think.or(self.cli.think).unwrap_or(false);
        let case_tier = case.tool_tier.as_deref().and_then(parse_tier);
        let image_paths = resolve_image_paths(case, self.cli.fixtures_dir.as_deref());
        let capture_raw = self.cli.capture_raw_sse;

        let mut messages: Vec<ChatMessage> = case.messages.clone();
        let mut startup_error: Option<(String, String)> = None;
        let mut images_attached = 0usize;
        match encode_case_images(&image_paths, &self.config) {
            Ok(images) => {
                images_attached = images.len();
                messages.push(ChatMessage::user(case.prompt.clone()).with_images(images));
            }
            Err(e) => startup_error = Some(("setup_error".into(), redact_error_message(&e))),
        }

        let mut role = match self.cli.force_role {
            ForceRole::Escalation => BenchRole::Escalation,
            _ => BenchRole::Primary,
        };
        let mut gate_action: Option<String> = None;
        let mut gate_tier: Option<ToolTier> = None;
        let mut routed_to_escalation = self.cli.force_role == ForceRole::Escalation;
        let mut gate_skip: Option<String> = match self.cli.force_role {
            ForceRole::Primary => Some("forced_primary".into()),
            ForceRole::Escalation => Some("forced_escalation".into()),
            ForceRole::Gate => None,
        };
        let mut gate_report: Option<decision::GateReport> = None;
        let mut gate_image_dims: Vec<GateImageDim> = Vec::new();
        if startup_error.is_none() && self.cli.force_role == ForceRole::Gate {
            if !self.config.backends.escalation.enabled || !self.config.routing.decision.enabled {
                gate_skip = Some("disabled".into());
            } else {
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
                if let Some(last_user) = messages
                    .iter()
                    .rev()
                    .find(|m| m.role == crate::chat::Role::User)
                {
                    for im in decision::gate_images(&self.config.routing.decision, &last_user.images) {
                        let meta = image_audit_meta(im);
                        gate_image_dims.push(GateImageDim {
                            mime: meta.mime,
                            width: meta.width,
                            height: meta.height,
                            bytes: meta.bytes,
                            sha256: meta.sha256,
                        });
                    }
                }
                match report.action {
                    GateAction::Escalate => {
                        role = BenchRole::Escalation;
                        gate_tier = Some(ToolTier::Full);
                        routed_to_escalation = true;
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
                gate_report = Some(report);
            }
        }
        let mut tier = case_tier.or(gate_tier).unwrap_or(ToolTier::Full);
        let cap = self.config.tools.max_tool_rounds.max(1);
        let max_rounds = case.max_rounds.map(|n| n.clamp(1, cap)).unwrap_or(cap);
        let max_guard = max_rounds + self.config.routing.max_tier_upgrades_per_turn as usize + 5;

        let mut hops: Vec<String> = Vec::new();
        match self.cli.force_role {
            ForceRole::Primary => hops.push(format!("forced -> {}", role.as_str())),
            ForceRole::Escalation => hops.push(format!("forced -> {}", role.as_str())),
            ForceRole::Gate => match &gate_skip {
                Some(reason) => hops.push(format!("gate skipped ({reason}) -> {}", role.as_str())),
                None => hops.push(format!(
                    "gate -> {} ({})",
                    gate_action.as_deref().unwrap_or("-"),
                    role.as_str()
                )),
            },
        }

        let decision_cfg = &self.config.routing.decision;
        let mut decision_audit = match &gate_report {
            Some(r) => DecisionAudit {
                model: r.model.clone(),
                raw_state: r.raw_state.clone(),
                raw_questions: r.raw_questions.clone(),
                raw_response: r.raw_response.clone(),
                needs_escalation: r.result.needs_escalation,
                esc_thr: decision_cfg.escalate_threshold,
                full_prob: r.result.tool_tier_full_prob,
                full_thr: decision_cfg.full_tools_promote_prob,
                tool_tier: r.result.tool_tier.map(|t| t.as_str().to_string()),
                initial_effort: r.result.initial_effort.clone(),
                action: Some(r.action.as_str().to_string()),
                routed_to_escalation,
                gate_skip: gate_skip.clone(),
                images_attached,
                images_sent: r.images,
                gate_image_dims,
                latency_ms: Some(r.latency_ms),
                timeout_ms: decision_cfg.timeout_ms,
                queued_ms,
                err: r.error.as_deref().map(redact_secret_tokens),
            },
            None => DecisionAudit {
                model: config::decision_label(decision_cfg),
                esc_thr: decision_cfg.escalate_threshold,
                full_thr: decision_cfg.full_tools_promote_prob,
                routed_to_escalation,
                gate_skip: gate_skip.clone(),
                images_attached,
                timeout_ms: decision_cfg.timeout_ms,
                queued_ms,
                ..DecisionAudit::default()
            },
        };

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
        let mut escalation_reason: Option<String> = None;
        let mut first_error: Option<(Option<u16>, String, String, Option<String>)> = None;
        let mut last: Option<RequestOutcome> = None;
        let mut sums = TokenSums::default();
        let mut durations = DurationSums::default();
        let mut speeds = SpeedValues::default();
        let mut first_ttft: Option<f64> = None;
        let mut first_content: Option<f64> = None;
        let mut first_reasoning: Option<f64> = None;
        let mut last_perf: Option<PerfTurnTelemetry> = None;
        let mut outbound_requests: Vec<OutboundRequestTelemetry> = Vec::new();
        let mut tool_loop_audit: Vec<ToolLoopAuditEntry> = Vec::new();
        let mut raw_sse_events: Vec<(usize, String)> = Vec::new();
        let mut raw_plaintext_any: Option<String> = None;
        let mut path_roles: Vec<String> = Vec::new();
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

            let request_index = request_count;
            path_roles.push(role.as_str().to_string());
            let outcome = if role == BenchRole::Primary {
                self.run_primary_request(&messages, tier, requested_think, synthesis, capture_raw)
                    .await
            } else {
                self.run_escalation_request(
                    &messages,
                    requested_think,
                    synthesis,
                    &mut esc_state,
                    capture_raw,
                )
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
            if first_content.is_none() {
                first_content = outcome.first_content_ms;
            }
            if first_reasoning.is_none() {
                first_reasoning = outcome.first_reasoning_ms;
            }
            for call in &outcome.structured_calls {
                structured_telemetry.push(telemetry_for_structured_call(call));
            }
            leak_snippets.extend(outcome.leak_snippets.iter().cloned());
            fallback_any |= outcome.fallback_parser_triggered;
            if let (Some(kind), Some(msg)) = (outcome.error_kind.clone(), outcome.error_message.clone()) {
                if first_error.is_none() {
                    first_error = Some((
                        outcome.http_status,
                        kind,
                        msg,
                        outcome.http_error_body.clone(),
                    ));
                }
            }
            if let Some(payload) = outcome.outbound_payload.clone() {
                outbound_requests.push(OutboundRequestTelemetry {
                    index: request_index,
                    role: outcome.role.clone(),
                    model: outcome.model.clone(),
                    body_bytes: outcome.outbound_body_bytes,
                    http_status: outcome.http_status,
                    error_kind: outcome.error_kind.clone(),
                    payload,
                });
            }
            if capture_raw {
                for payload in &outcome.raw_sse {
                    raw_sse_events.push((request_index, payload.clone()));
                }
            }
            if outcome.perf_turn.is_some() {
                last_perf = outcome.perf_turn.clone();
            }
            if raw_plaintext_any.is_none() && outcome.raw_plaintext_before_parse.is_some() {
                raw_plaintext_any = outcome.raw_plaintext_before_parse.clone();
            }
            tool_loop_audit.push(ToolLoopAuditEntry {
                request_index,
                role: outcome.role.clone(),
                model: outcome.model.clone(),
                tool_tier: outcome.tool_tier.clone(),
                synthesis,
                finish_reason: outcome.finish_reason.clone(),
                structured_tool_calls: outcome.structured_calls.len(),
                recovered_tool_calls: outcome.recovered_calls.len(),
                plaintext_fallback_used: outcome.fallback_parser_triggered,
                plaintext_leak_snippets: outcome.leak_snippets.len(),
                intercepted: Vec::new(),
                dispatched: Vec::new(),
                dispatched_count: 0,
                tool_rounds_after: tool_rounds,
                stage: String::new(),
            });
            let outcome = outcome;
            last = Some(outcome.clone());

            if outcome.error_message.is_some() {
                if let Some(a) = tool_loop_audit.last_mut() {
                    a.stage = "error".into();
                }
                break;
            }
            if synthesis {
                // A synthesis request runs with tools omitted; stray tool calls are ignored.
                if let Some(a) = tool_loop_audit.last_mut() {
                    a.stage = "synthesis".into();
                }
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
                        if let Some(a) = tool_loop_audit.last_mut() {
                            a.intercepted
                                .push(format!("request_more_tools:{}->{}", tier.as_str(), want.as_str()));
                            a.stage = "routing_intercept".into();
                        }
                        hops.push(format!(
                            "primary({}) -> request_more_tools -> primary({})",
                            tier.as_str(),
                            want.as_str()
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
                    if let Some(a) = tool_loop_audit.last_mut() {
                        a.intercepted
                            .push(format!("request_more_tools_ignored:{}", want.as_str()));
                    }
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
                        routed_to_escalation = true;
                        escalation_reason = Some(reason.clone());
                        logging::info(&escalation::log_trigger("auto", &reason, false));
                        if let Some(a) = tool_loop_audit.last_mut() {
                            a.intercepted.push(format!("escalate_reasoning:{reason}"));
                            a.stage = "routing_intercept".into();
                        }
                        hops.push(format!(
                            "primary({}) -> escalation (escalate_reasoning{})",
                            tier.as_str(),
                            if reason.trim().is_empty() { String::new() } else { format!(": {reason}") }
                        ));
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
                        if let Some(a) = tool_loop_audit.last_mut() {
                            a.intercepted.push(format!("return_to_primary:{reason}"));
                            a.stage = "routing_intercept".into();
                        }
                        hops.push(format!(
                            "escalation -> primary(full) (return_to_primary{})",
                            if reason.trim().is_empty() { String::new() } else { format!(": {reason}") }
                        ));
                        role = BenchRole::Primary;
                        continue;
                    }
                    escalation::ReturnIntercept::Ignored | escalation::ReturnIntercept::None => {}
                }
                // Stray escalation calls on an escalated turn are dropped.
                let _ = escalation::intercept_escalation_call(&mut calls, false, false, true);
            }

            if calls.is_empty() {
                if let Some(a) = tool_loop_audit.last_mut() {
                    a.stage = "final".into();
                }
                break;
            }
            if tool_rounds >= max_rounds {
                synthesis = true;
                if let Some(a) = tool_loop_audit.last_mut() {
                    a.stage = "synthesis_scheduled".into();
                }
                continue;
            }

            let mut assistant = ChatMessage::assistant(outcome.history_content.clone());
            assistant.tool_calls = calls.clone();
            assistant.reasoning = if outcome.reasoning.is_empty() {
                None
            } else {
                Some(outcome.reasoning.clone())
            };
            assistant.model = Some(outcome.model.clone());
            assistant.source = Some(outcome.role.clone());
            messages.push(assistant);
            let mut dispatched = Vec::new();
            for call in &calls {
                executed_names.push(call.function.name.clone());
                dispatched.push(call.function.name.clone());
                let result = dry_run_tool_result(
                    &call.function.name,
                    &call.function.arguments,
                    &case.mock_tool_results,
                );
                messages.push(ChatMessage::tool(call.id.clone(), result));
            }
            tool_rounds += 1;
            if let Some(a) = tool_loop_audit.last_mut() {
                a.dispatched = dispatched;
                a.dispatched_count = calls.len();
                a.tool_rounds_after = tool_rounds;
                a.stage = "tool_round".into();
            }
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
                first_error = Some((None, kind, msg, None));
            }
        }
        if guard_hit && first_error.is_none() {
            first_error = Some((
                None,
                "loop_guard".into(),
                format!("bench request guard reached ({max_guard} requests)"),
                None,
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

        decision_audit.routed_to_escalation = routed_to_escalation;
        let answered_by = last_outcome.role.clone();
        let final_model = last_outcome.model.clone();
        let mut path_chain: Vec<String> = Vec::new();
        for r in &path_roles {
            if path_chain.last() != Some(r) {
                path_chain.push(r.clone());
            }
        }
        let final_path = if path_chain.is_empty() {
            answered_by.clone()
        } else {
            path_chain.join("->")
        };

        let mut full_messages = full_messages_json(&last_outcome.system_prompt, &messages);
        if !last_outcome.content.is_empty()
            || !last_outcome.reasoning.is_empty()
            || last_outcome.error_message.is_none()
        {
            let mut final_msg = ChatMessage::assistant(last_outcome.content.clone());
            final_msg.reasoning = if last_outcome.reasoning.is_empty() {
                None
            } else {
                Some(last_outcome.reasoning.clone())
            };
            final_msg.model = Some(last_outcome.model.clone());
            final_msg.source = Some(last_outcome.role.clone());
            full_messages.push(message_to_full_json(&final_msg));
        }

        let leaks = dedup_keep_order(leak_snippets);
        let error_ref = first_error
            .as_ref()
            .map(|(_, kind, msg, _)| format!("{kind}: {msg}"));
        let (expect_pass, failures) = evaluate_expect(
            case.expect.as_ref(),
            &executed_names,
            &leaks,
            error_ref.as_deref(),
        );
        let (http_status, error_kind, error_message, http_error_body) = match &first_error {
            Some((status, kind, msg, body)) => {
                (*status, Some(kind.clone()), Some(msg.clone()), body.clone())
            }
            None => (None, None, None, None),
        };

        let total_ms = case_started.elapsed().as_secs_f64() * 1000.0;
        let timings = BenchTimings {
            ttft_ms: first_ttft,
            first_content_ms: first_content,
            first_reasoning_ms: first_reasoning,
            total_ms,
            prefill_duration_s: durations.prefill,
            decoding_duration_s: durations.decoding,
            prefill_tps: speeds.prefill_tps,
            decoding_tps: speeds.decoding_tps,
        };
        let usage = UsageTelemetry {
            prompt_tokens: sums.prompt,
            completion_tokens: sums.completion,
            cached_tokens: sums.cached,
            active_kv_tokens: last_outcome.active_kv_tokens,
            prefill_duration_s: durations.prefill,
            decoding_duration_s: durations.decoding,
            prefill_tps: speeds.prefill_tps,
            decoding_tps: speeds.decoding_tps,
            flm_prefix_cache: last_outcome.flm_prefix_cache.clone(),
            dflash: last_outcome.dflash.clone(),
        };

        let mut raw_sse_path: Option<String> = None;
        let mut raw_sse_event_count: Option<usize> = None;
        if capture_raw {
            let dir = self
                .cli
                .sse_dir
                .as_ref()
                .ok_or_else(|| "--capture-raw-sse requires --sse-dir <dir>".to_string())?;
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("create sse dir {}: {e}", dir.display()))?;
            let path = dir.join(format!(
                "run_{}_{}.jsonl",
                run_index,
                sanitize_file_component(&case.id)
            ));
            let mut file = std::fs::File::create(&path)
                .map_err(|e| format!("create raw SSE file {}: {e}", path.display()))?;
            for (req_idx, payload) in &raw_sse_events {
                let line = serde_json::json!({"request": req_idx, "data": payload}).to_string();
                writeln!(file, "{line}")
                    .map_err(|e| format!("write raw SSE file {}: {e}", path.display()))?;
            }
            raw_sse_path = Some(path.display().to_string());
            raw_sse_event_count = Some(raw_sse_events.len());
        }

        let fallback_reason = escalation_reason.clone().or_else(|| {
            if self.cli.force_role == ForceRole::Escalation {
                Some("forced_escalation".into())
            } else if gate_action.as_deref() == Some("escalate") {
                Some("gate_escalate".into())
            } else {
                None
            }
        });
        Ok(BenchResult {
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
            total_ms,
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
            think_field_sent: last_outcome.think_field_sent.clone(),
            repeat_idx: run_index,
            content: last_outcome.content.clone(),
            reasoning: last_outcome.reasoning.clone(),
            http_error_body,
            system_prompt: last_outcome.system_prompt.clone(),
            image_paths,
            full_messages,
            plaintext_fallback_used: fallback_any,
            raw_plaintext_before_parse: raw_plaintext_any,
            tool_loop_audit,
            outbound_requests,
            timings,
            usage,
            perf_turn: last_perf.or_else(|| last_outcome.perf_turn.clone()),
            decision: decision_audit,
            hops,
            fallback_reason,
            offline_reason: None,
            final_path,
            answered_by,
            final_model,
            raw_sse_path,
            raw_sse_event_count,
        })
    }
}

fn sanitize_file_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() { "case".into() } else { cleaned }
}

// ------------------------------------------------------------------ Entry point

fn say(msg: &str) {
    // Ignore write errors: a GUI-subsystem release binary may have no attached
    // console, and a diagnostic line must never panic a benchmark run.
    let _ = writeln!(std::io::stderr(), "{msg}");
}

async fn run_cases(cli: &BenchCli, config: Config, cases: Vec<BenchCase>) -> Result<String, String> {
    let started_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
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

    // Run slots in canonical (case-major, repeat-minor) order.
    struct RunSlot {
        case_idx: usize,
        run_index: usize,
    }
    let mut slots: Vec<RunSlot> = Vec::new();
    for case_idx in 0..cases.len() {
        for run_index in 0..cli.repeat {
            slots.push(RunSlot { case_idx, run_index });
        }
    }

    // Group slots by `concurrency_group`; groups run concurrently, slots within
    // a group run sequentially with the case's `delay_ms` and `--cooldown-ms`.
    let mut group_keys: Vec<String> = Vec::new();
    let mut group_slots: Vec<Vec<usize>> = Vec::new();
    for (si, slot) in slots.iter().enumerate() {
        let key = cases[slot.case_idx]
            .concurrency_group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("__default__")
            .to_string();
        match group_keys.iter().position(|k| k == &key) {
            Some(pos) => group_slots[pos].push(si),
            None => {
                group_keys.push(key);
                group_slots.push(vec![si]);
            }
        }
    }

    let futs: Vec<_> = group_slots
        .iter()
        .map(|idxs| {
            let runner = &runner;
            let cases = &cases;
            let slots = &slots;
            async move {
                let mut local: Vec<(usize, BenchResult)> = Vec::new();
                let group_total = idxs.len();
                let mut done = 0usize;
                for &si in idxs {
                    let slot = &slots[si];
                    let case = &cases[slot.case_idx];
                    let queued_at = Instant::now();
                    let delay = case.delay_ms.unwrap_or(0);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    let queued_ms = queued_at.elapsed().as_secs_f64() * 1000.0;
                    let result = match runner
                        .run_case_at(case, slot.run_index, queued_ms)
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            let mut r = BenchResult {
                                id: case.id.clone(),
                                category: case.category.clone(),
                                run_index: slot.run_index,
                                repeat_idx: slot.run_index,
                                ..BenchResult::default()
                            };
                            r.failures = vec![e.clone()];
                            r.error_kind = Some("output_error".into());
                            r.error_message = Some(e);
                            r
                        }
                    };
                    local.push((si, result));
                    done += 1;
                    if cli.cooldown_ms > 0 && done < group_total {
                        tokio::time::sleep(Duration::from_millis(cli.cooldown_ms)).await;
                    }
                }
                Ok::<Vec<(usize, BenchResult)>, String>(local)
            }
        })
        .collect();

    let mut results: Vec<Option<BenchResult>> = (0..slots.len()).map(|_| None).collect();
    for group_result in futures_util::future::join_all(futs).await {
        for (si, result) in group_result? {
            results[si] = Some(result);
        }
    }

    let mut emitted = 0usize;
    let mut passed = 0usize;
    for result in results.into_iter().flatten() {
        if result.expect_pass {
            passed += 1;
        }
        let line =
            serde_json::to_string(&result).map_err(|e| format!("serialize telemetry: {e}"))?;
        output
            .write_all(line.as_bytes())
            .and_then(|_| output.write_all(b"\n"))
            .and_then(|_| output.flush())
            .map_err(|e| format!("write output JSONL: {e}"))?;
        emitted += 1;
    }

    let finished_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if let Some(meta_path) = &cli.meta_out {
        let meta = run_meta_json(
            cli,
            &runner.config,
            &config::config_path(),
            cases.len(),
            emitted,
            passed,
            &started_at,
            &finished_at,
        );
        if let Some(parent) = meta_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create meta directory {}: {e}", parent.display()))?;
            }
        }
        let text = serde_json::to_string_pretty(&meta)
            .map_err(|e| format!("serialize run meta: {e}"))?;
        std::fs::write(meta_path, text)
            .map_err(|e| format!("write run meta {}: {e}", meta_path.display()))?;
    }

    let target = match &cli.out {
        Some(p) => format!("output={}", p.display()),
        None => "output=stdout".to_string(),
    };
    Ok(format!("bench: {emitted} runs, {passed} expect_pass, {target}"))
}

/// Build the `--meta-out` document: version, git SHA, redacted effective config
/// snapshot + config SHA-256, CLI args, tool-loop caps and decision config.
pub fn run_meta_json(
    cli: &BenchCli,
    cfg: &Config,
    config_path: &Path,
    case_count: usize,
    run_count: usize,
    passed_count: usize,
    started_at: &str,
    finished_at: &str,
) -> Value {
    let (config_sha256, config_sha256_source) = match std::fs::read(config_path) {
        Ok(bytes) => (sha256_hex(&bytes), "file"),
        Err(_) => {
            let text = toml::to_string_pretty(cfg).unwrap_or_default();
            (sha256_hex(text.as_bytes()), "effective_toml")
        }
    };
    let config_snapshot = serde_json::to_value(cfg)
        .map(|v| redact_json_secrets(&v))
        .unwrap_or(Value::Null);
    let decision_config = serde_json::to_value(&cfg.routing.decision)
        .map(|v| redact_json_secrets(&v))
        .unwrap_or(Value::Null);
    let cli_args: Vec<Value> = cli
        .raw_args
        .iter()
        .map(|a| Value::String(redact_secret_tokens(a)))
        .collect();
    let path_string = |p: &Option<PathBuf>| match p {
        Some(v) => Value::String(v.to_string_lossy().to_string()),
        None => Value::Null,
    };
    serde_json::json!({
        "schema": "saccade-bench-run-meta-v3",
        "git_sha": option_env!("SACCADE_GIT_SHA").unwrap_or("unknown"),
        "version": crate::APP_VERSION,
        "timestamp": finished_at,
        "started_at": started_at,
        "finished_at": finished_at,
        "case_count": case_count,
        "run_count": run_count,
        "expect_pass_count": passed_count,
        "cli_args": cli_args,
        "cli": {
            "bench": cli.bench.to_string_lossy(),
            "out": path_string(&cli.out),
            "force_role": cli.force_role.as_str(),
            "think": cli.think,
            "repeat": cli.repeat,
            "cooldown_ms": cli.cooldown_ms,
            "dry_run_tools": cli.dry_run_tools,
            "meta_out": path_string(&cli.meta_out),
            "capture_raw_sse": cli.capture_raw_sse,
            "sse_dir": path_string(&cli.sse_dir),
            "fixtures_dir": path_string(&cli.fixtures_dir),
        },
        "config_path": config_path.to_string_lossy(),
        "config_sha256": config_sha256,
        "config_sha256_source": config_sha256_source,
        "config": config_snapshot,
        "tool_round_cap": cfg.tools.max_tool_rounds,
        "plaintext_tool_fallback": cfg.tools.plaintext_tool_fallback,
        "max_repeat_tool_failures": cfg.tools.max_repeat_tool_failures,
        "decision_config": decision_config,
    })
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
    use serde_json::json;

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
    fn ignores_unknown_suite_metadata_and_reads_scheduling_fields() {
        let input = r#"{"id":"enriched_01","suite":"saccade-bench-v3","schema_version":3,"fixture":"ticket-42","prompt":"hello","concurrency_group":"groupA","delay_ms":25,"metadata":{"owner":"qa","tags":["smoke","v3"]},"expect":{"tool_names":[]}}
{"prompt":"plain sequential"}
"#;
        let cases = parse_cases(input).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].id, "enriched_01");
        assert_eq!(cases[0].concurrency_group.as_deref(), Some("groupA"));
        assert_eq!(cases[0].delay_ms, Some(25));
        assert_eq!(cases[0].prompt, "hello");
        assert!(cases[1].concurrency_group.is_none());
        assert!(cases[1].delay_ms.is_none());
        assert_eq!(cases[1].id, "case_0002");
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
            ..Default::default()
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
            "repeat_idx", "content", "reasoning", "http_error_body", "system_prompt",
            "image_paths", "full_messages", "plaintext_fallback_used",
            "raw_plaintext_before_parse", "tool_loop_audit", "outbound_requests", "timings",
            "usage", "perf_turn", "decision", "hops", "fallback_reason", "offline_reason",
            "final_path", "answered_by", "final_model", "raw_sse_path", "raw_sse_event_count",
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

        // v3 flags: --meta-out, --capture-raw-sse/--sse-dir, --fixtures-dir.
        let v3: Vec<String> = [
            "--bench", "suite.jsonl", "--out", "results.jsonl", "--meta-out", "run_meta.json",
            "--capture-raw-sse", "--sse-dir", "raw_sse", "--fixtures-dir", "fixtures",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let c = parse_cli(&v3).unwrap().unwrap();
        assert_eq!(c.meta_out, Some(PathBuf::from("run_meta.json")));
        assert!(c.capture_raw_sse);
        assert_eq!(c.sse_dir, Some(PathBuf::from("raw_sse")));
        assert_eq!(c.fixtures_dir, Some(PathBuf::from("fixtures")));
        assert_eq!(c.raw_args, v3);
        let d = parse_cli(&["--bench", "in.jsonl", "--sse-dir", "sse"].iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .unwrap()
            .unwrap();
        assert!(d.capture_raw_sse, "--sse-dir implies capture");
        assert!(parse_cli(&["--bench", "in.jsonl", "--capture-raw-sse"].iter().map(|s| s.to_string()).collect::<Vec<_>>()).is_err());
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
        assert_eq!(result.decision.gate_skip.as_deref(), Some("forced_primary"));
        assert!(!result.decision.routed_to_escalation);
        assert_eq!(result.answered_by, "primary");
        assert_eq!(result.final_model, "mock-model");
        assert_eq!(result.final_path, "primary");
        assert_eq!(result.repeat_idx, 0);
        assert_eq!(result.content, "The mock screen is blank.");
        assert_eq!(result.plaintext_fallback_used, false);
        assert_eq!(result.outbound_requests.len(), 2);
        assert_eq!(result.outbound_requests[0].role, "primary");
        assert_eq!(result.outbound_requests[0].payload["messages"][0]["role"], "system");
        assert!(result.outbound_requests[0].payload.get("tools").is_some());
        assert!(!result.tool_loop_audit.is_empty());
        assert_eq!(result.tool_loop_audit[0].stage, "tool_round");
        assert_eq!(result.tool_loop_audit[0].dispatched, vec!["capture_screen".to_string()]);
        assert_eq!(result.tool_loop_audit[1].stage, "final");
        assert_eq!(result.full_messages[0]["role"], "system");
        assert!(result.full_messages.iter().any(|m| m["role"] == "tool"));
        assert!(result.full_messages.last().unwrap()["content"] == "The mock screen is blank.");
        assert_eq!(result.usage.prompt_tokens, Some(260));
        assert_eq!(result.timings.ttft_ms, result.ttft_ms);
        assert!(result.timings.total_ms > 0.0);
        assert!(result.perf_turn.is_some());
        assert!(result.decision.timeout_ms > 0);
        assert_eq!(result.decision.images_attached, 0);
        assert!(!result.hops.is_empty());
    }
    #[test]
    fn sha256_and_secret_redaction_helpers() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let body = format!(
            "first line\nAuthorization: Bearer abc123.def\napi_key=sk-live-secret999\n{}\nlast line",
            "payload ".repeat(200)
        );
        let red = redact_secret_tokens(&body);
        assert!(!red.contains("abc123.def"), "{red}");
        assert!(!red.contains("sk-live-secret999"), "{red}");
        assert!(red.contains("[redacted]"));
        assert!(red.contains('\n'), "newlines preserved");
        assert!(red.len() > body.len() / 2, "body stays untruncated");
        assert!(red.contains("last line"));

        let json_like = r#"{"error":"bad","api_key":"keyvalue","note":"sk-body-secret"}"#;
        let red2 = redact_secret_tokens(json_like);
        assert!(!red2.contains("keyvalue"), "{red2}");
        assert!(!red2.contains("sk-body-secret"), "{red2}");

        assert!(!secret_key_name("api_key_env"));
        assert!(secret_key_name("Authorization"));
        assert!(secret_key_name("x-api-key"));
        assert!(!secret_key_name("max_tokens"));
        assert!(!secret_key_name("prompt_tokens"));
    }

    #[test]
    fn image_placeholder_replaces_base64_data_urls() {
        let png = ImageAttachment {
            mime: "image/png".into(),
            data_b64: base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3, 4, 5]),
            width: 64,
            height: 32,
            label: Some("shot.png".into()),
        };
        let placeholder = image_placeholder(&png);
        let sha = sha256_hex(&[1u8, 2, 3, 4, 5]);
        assert_eq!(placeholder, format!("<image sha256={sha} bytes=5 dims=64x32>"));
        let mut map = BTreeMap::new();
        map.insert(png.data_url(), placeholder.clone());
        let payload = json!({
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": png.data_url()}}
            ]}]
        });
        let sanitized = sanitize_outbound_payload(&payload, &map);
        let text = serde_json::to_string(&sanitized).unwrap();
        assert!(!text.contains("base64"), "{text}");
        assert!(text.contains(&placeholder), "{text}");
        assert_eq!(sanitized["messages"][0]["content"][1]["image_url"]["url"], placeholder);

        // full_messages keeps reasoning_content, tool_calls and tool results.
        let mut assistant = ChatMessage::assistant("calling");
        assistant.reasoning = Some("why".into());
        assistant.tool_calls = vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall {
                name: "capture_screen".into(),
                arguments: "{}".into(),
            },
        }];
        let tool_msg = ChatMessage::tool("c1", "mock result");
        let full = full_messages_json("SYS", &[assistant, tool_msg]);
        assert_eq!(full[0]["role"], "system");
        assert_eq!(full[1]["reasoning_content"], "why");
        assert_eq!(full[1]["tool_calls"][0]["function"]["name"], "capture_screen");
        assert_eq!(full[2]["role"], "tool");
        assert_eq!(full[2]["tool_call_id"], "c1");
    }

    #[tokio::test]
    async fn captures_full_untruncated_content_reasoning_usage_and_outbound() {
        let c1 = "Answer body ".repeat(60);
        let c2 = "final tail ".repeat(50);
        let full_content = format!("{c1}{c2}");
        let reasoning = "reasoning step ".repeat(80);
        let body = format!(
            "{}{}{}{}{}",
            format_args!(
                "data: {}\n\n",
                serde_json::to_string(&json!({"model":"mock-model","choices":[{"index":0,"delta":{"reasoning_content":reasoning}}]})).unwrap()
            ),
            format_args!(
                "data: {}\n\n",
                serde_json::to_string(&json!({"model":"mock-model","choices":[{"index":0,"delta":{"content":c1}}]})).unwrap()
            ),
            format_args!(
                "data: {}\n\n",
                serde_json::to_string(&json!({"model":"mock-model","choices":[{"index":0,"delta":{"content":c2},"finish_reason":"stop"}]})).unwrap()
            ),
            format_args!(
                "data: {}\n\n",
                serde_json::to_string(&json!({"model":"mock-model","choices":[],"usage":{"prompt_tokens":90,"completion_tokens":40,"cached_tokens":10,"active_kv_tokens":80,"prefill_duration_ttft":0.1,"decoding_duration":0.4,"prefill_speed_tps":900.0,"decoding_speed_tps":100.0,"flm_prefix_cache":{"hit_tokens":42},"dflash":{"accepted":7,"proposed":9}}})).unwrap()
            ),
            "data: [DONE]\n\n"
        );
        let (base_url, handle) = mock_sse_server(vec![body]);
        let mut cfg = Config::default();
        cfg.system_prompt = "SYSTEM BASE".into();
        cfg.backends.primary.base_url = base_url;
        cfg.backends.primary.chat_path = "/chat/completions".into();
        cfg.backends.primary.model = "mock-model".into();
        cfg.backends.primary.max_tokens = 64;
        cfg.tools.enabled = false;
        cfg.research.mode = SearchMode::Offline;

        let runner = BenchRunner::new(BenchCli::default_for("unused.jsonl"), cfg).await.unwrap();
        let case = BenchCase {
            id: "full_outputs".into(),
            prompt: "give me the full answer".into(),
            ..Default::default()
        };
        let result = runner.run_case(&case, 0).await;
        let _ = handle.join();

        assert_eq!(result.content, full_content);
        assert!(result.content.chars().count() > 300);
        assert_eq!(result.content_preview, content_preview(&full_content));
        assert_eq!(result.reasoning, reasoning);
        assert!(result.reasoning.chars().count() > 300);
        assert_eq!(result.plaintext_fallback_used, false);
        assert_eq!(result.raw_plaintext_before_parse, None);
        assert!(result.timings.first_content_ms.is_some());
        assert!(result.timings.first_reasoning_ms.is_some());
        assert!(result.timings.first_reasoning_ms <= result.timings.first_content_ms);
        assert_eq!(result.usage.prompt_tokens, Some(90));
        assert_eq!(result.usage.flm_prefix_cache, Some(json!({"hit_tokens":42})));
        assert_eq!(result.usage.dflash, Some(json!({"accepted":7,"proposed":9})));
        assert_eq!(result.outbound_requests.len(), 1);
        assert_eq!(result.outbound_requests[0].index, 0);
        assert_eq!(result.outbound_requests[0].body_bytes > 0, true);
        assert_eq!(result.outbound_requests[0].payload["model"], "mock-model");
        assert_eq!(result.system_prompt, "SYSTEM BASE");
        assert!(result.system_prompt.contains("TOOLS") == false);
        assert_eq!(result.full_messages.last().unwrap()["content"], full_content);
        assert_eq!(
            result.full_messages.last().unwrap()["reasoning_content"],
            reasoning
        );
        assert_eq!(result.final_path, "primary");
    }

    #[tokio::test]
    async fn plaintext_fallback_used_propagates_to_audit_and_telemetry() {
        let first_body = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::to_string(&json!({"model":"mock-model","choices":[{"index":0,"delta":{"content":"capture_screen{}"},"finish_reason":"stop"}]})).unwrap()
        );
        let second_body = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::to_string(&json!({"model":"mock-model","choices":[{"index":0,"delta":{"content":"Tool result noted."},"finish_reason":"stop"}]})).unwrap()
        );
        let (base_url, handle) = mock_sse_server(vec![first_body, second_body]);

        let mut cfg = Config::default();
        cfg.system_prompt = "SYSTEM BASE".into();
        cfg.backends.primary.base_url = base_url;
        cfg.backends.primary.chat_path = "/chat/completions".into();
        cfg.backends.primary.model = "mock-model".into();
        cfg.tools.enabled = true;
        cfg.tools.plaintext_tool_fallback = true;
        cfg.research.mode = SearchMode::Offline;

        let runner = BenchRunner::new(BenchCli::default_for("unused.jsonl"), cfg).await.unwrap();
        let case = BenchCase {
            id: "plaintext_fallback_01".into(),
            prompt: "show the screen".into(),
            tool_tier: Some("full".into()),
            max_rounds: Some(2),
            expect: Some(BenchExpect {
                tool_names: vec!["capture_screen".into()],
                forbid_plaintext_tool: false,
            }),
            ..Default::default()
        };
        let result = runner.run_case(&case, 0).await;
        let _ = handle.join();

        assert!(result.expect_pass, "{:?}", result.failures);
        assert!(result.plaintext_fallback_used);
        assert!(result.fallback_parser_triggered);
        assert_eq!(
            result.raw_plaintext_before_parse.as_deref(),
            Some("capture_screen{}")
        );
        assert!(result.structured_tool_calls.is_empty());
        assert!(result.plaintext_tool_leaks);
        assert!(result.tool_names_called.contains(&"capture_screen".to_string()));
        assert_eq!(result.tool_rounds, 1);
        assert_eq!(result.request_count, 2);
        assert_eq!(result.content, "Tool result noted.");
        assert_eq!(result.tool_loop_audit.len(), 2);
        let first_audit = &result.tool_loop_audit[0];
        assert!(first_audit.plaintext_fallback_used);
        assert_eq!(first_audit.recovered_tool_calls, 1);
        assert_eq!(first_audit.structured_tool_calls, 0);
        assert_eq!(first_audit.dispatched, vec!["capture_screen".to_string()]);
        assert_eq!(first_audit.stage, "tool_round");
        assert!(!result.tool_loop_audit[1].plaintext_fallback_used);
        // Transcript keeps the recovered assistant tool call and tool result.
        let roles: Vec<&str> = result
            .full_messages
            .iter()
            .filter_map(|m| m["role"].as_str())
            .collect();
        assert!(roles.contains(&"assistant"));
        assert!(roles.contains(&"tool"));
    }

    #[tokio::test]
    async fn forced_escalation_sets_routed_to_escalation_and_answered_by() {
        let body = concat!(
            "data: {\"model\":\"mock-esc\",\"choices\":[{\"delta\":{\"content\":\"escalated answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, handle) = mock_sse_server(vec![body.to_string()]);
        let mut cfg = Config::default();
        cfg.backends.escalation.enabled = true;
        cfg.backends.escalation.model = "mock-esc".into();
        cfg.backends.escalation.base_url = base_url;
        cfg.backends.escalation.chat_path = "/chat/completions".into();
        cfg.backends.escalation.first_token_timeout_ms = 2000;
        cfg.backends.escalation.request_timeout_ms = 5000;
        cfg.backends.escalation.stream_idle_timeout_ms = 2000;
        cfg.backends.escalation.supports_return_to_primary_tool = false;
        cfg.tools.enabled = false;
        cfg.research.mode = SearchMode::Offline;

        let mut cli = BenchCli::default_for("unused.jsonl");
        cli.force_role = ForceRole::Escalation;
        let runner = BenchRunner::new(cli, cfg).await.unwrap();
        let case = BenchCase {
            id: "escalated_case".into(),
            prompt: "hard question".into(),
            ..Default::default()
        };
        let result = runner.run_case(&case, 0).await;
        let _ = handle.join();

        assert_eq!(result.role, "escalation");
        assert_eq!(result.answered_by, "escalation");
        assert_eq!(result.final_model, "mock-esc");
        assert_eq!(result.final_path, "escalation");
        assert!(result.decision.routed_to_escalation);
        assert_eq!(
            result.decision.gate_skip.as_deref(),
            Some("forced_escalation")
        );
        assert_eq!(result.decision.action, None);
        assert_eq!(result.decision.raw_state, None);
        assert_eq!(result.content, "escalated answer");
        assert_eq!(result.outbound_requests.len(), 1);
        assert_eq!(result.outbound_requests[0].role, "escalation");
        assert_eq!(result.outbound_requests[0].payload["model"], "mock-esc");
        assert!(result.perf_turn.is_some());
        assert_eq!(result.perf_turn.as_ref().unwrap().path, "escalation");
    }

    #[test]
    fn run_meta_json_redacts_secret_keys_and_reports_config() {
        let mut cfg = Config::default();
        cfg.backends.primary.api_key_env = Some("MY_PROVIDER_KEY_ENV".into());
        cfg.backends.escalation
            .extra_headers
            .insert("Authorization".into(), "Bearer super-secret-token-123".into());
        cfg.backends.escalation
            .extra_headers
            .insert("X-Api-Key".into(), "sk-or-secret-123456".into());
        cfg.backends.escalation
            .extra_headers
            .insert("X-Priority".into(), "high".into());
        cfg.routing.decision.model = "gate-model".into();

        let mut cli = BenchCli::default_for("suite.jsonl");
        cli.raw_args = vec![
            "--bench".into(),
            "suite.jsonl".into(),
            "--out".into(),
            "results.jsonl".into(),
            "--sk-cli-secret-123".into(),
        ];
        let missing = std::env::temp_dir().join("saccade-bench-missing-config-xyz.toml");
        let meta = run_meta_json(
            &cli,
            &cfg,
            &missing,
            2,
            3,
            2,
            "2026-12-29T05:00:00.000Z",
            "2026-12-29T05:00:05.000Z",
        );
        let v = &meta;
        assert_eq!(v["version"], crate::APP_VERSION);
        assert!(v["git_sha"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
        assert_eq!(v["config_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(v["config_sha256_source"], "effective_toml");
        assert_eq!(v["case_count"], 2);
        assert_eq!(v["run_count"], 3);
        assert_eq!(v["expect_pass_count"], 2);
        assert_eq!(v["tool_round_cap"], json!(cfg.tools.max_tool_rounds));
        assert_eq!(v["plaintext_tool_fallback"], json!(cfg.tools.plaintext_tool_fallback));
        assert_eq!(v["decision_config"]["model"], "gate-model");
        assert_eq!(v["decision_config"]["escalate_threshold"], json!(cfg.routing.decision.escalate_threshold));
        assert_eq!(
            v["config"]["backends"]["escalation"]["extra_headers"]["Authorization"],
            json!("[redacted]")
        );
        assert_eq!(
            v["config"]["backends"]["escalation"]["extra_headers"]["X-Api-Key"],
            json!("[redacted]")
        );
        assert_eq!(
            v["config"]["backends"]["escalation"]["extra_headers"]["X-Priority"],
            json!("high")
        );
        assert_eq!(
            v["config"]["backends"]["primary"]["api_key_env"],
            json!("MY_PROVIDER_KEY_ENV")
        );
        assert_eq!(v["cli"]["force_role"], "primary");
        assert_eq!(v["cli"]["bench"], "suite.jsonl");
        let text = serde_json::to_string(&meta).unwrap();
        assert!(!text.contains("super-secret-token-123"), "token leaked");
        assert!(!text.contains("sk-or-secret-123456"), "api key leaked");
        assert!(!text.contains("sk-cli-secret-123"), "cli secret leaked");
        assert!(text.contains("[redacted]"));
        // Secrets scrubbed from every CLI arg string, other args intact.
        let args = v["cli_args"].as_array().unwrap();
        assert!(args.iter().any(|a| a == "--bench"));
        assert!(args
            .iter()
            .any(|a| a.as_str().unwrap_or("").contains("[redacted]")));
        assert!(!text.contains("sk-cli"));
    }

    #[tokio::test]
    async fn raw_sse_capture_writes_linked_jsonl_and_counts_events() {
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            serde_json::to_string(&json!({"model":"mock-model","choices":[{"index":0,"delta":{"content":"captured answer"},"finish_reason":"stop"}]})).unwrap(),
            serde_json::to_string(&json!({"model":"mock-model","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3}})).unwrap()
        );
        let (base_url, handle) = mock_sse_server(vec![body]);
        let mut cfg = Config::default();
        cfg.backends.primary.base_url = base_url;
        cfg.backends.primary.chat_path = "/chat/completions".into();
        cfg.backends.primary.model = "mock-model".into();
        cfg.tools.enabled = false;
        cfg.research.mode = SearchMode::Offline;

        let dir = std::env::temp_dir().join(format!(
            "saccade-bench-sse-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let mut cli = BenchCli::default_for("unused.jsonl");
        cli.capture_raw_sse = true;
        cli.sse_dir = Some(dir.clone());
        cli.fixtures_dir = None;
        let runner = BenchRunner::new(cli, cfg).await.unwrap();
        let case = BenchCase {
            id: "sse_case/one".into(),
            prompt: "capture me".into(),
            ..Default::default()
        };
        let result = runner.run_case(&case, 2).await;
        let _ = handle.join();

        assert_eq!(result.raw_sse_event_count, Some(3));
        let path = result.raw_sse_path.expect("raw sse path");
        assert!(path.ends_with("run_2_sse_case_one.jsonl"), "{path}");
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["request"], 0);
        assert!(first["data"].as_str().unwrap().contains("captured answer"));
        let last: Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(last["data"], "[DONE]");
        let _ = std::fs::remove_dir_all(&dir);
    }

}
