//! Windows UI layer: an eframe/egui window driven by platform events
//! (global hotkeys, tray, region selector, selected text) and streaming
//! responses from the local OpenAI-compatible backend.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Color32, RichText};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use serde_json::Value;

use crate::attachments;
use crate::chat::{ChatMessage, Conversation, ImageAttachment, Role, ToolCall, VisionModel};
use crate::config::{self, Config, ScreenshotFormat, ThemeMode};
use crate::escalation::{self, EscErrorKind, EscEvent, EscalationClient, EscalationIntercept, FallbackChoice};
use crate::decision::{self, GateAction, GateReport, ProbeCache, ToolTier};
use crate::design::{self, AlertTone, ButtonVariant, Palette};
use crate::endpoint_test::{self, EndpointRole, EndpointTestReport};
use crate::remote_health::{self, BreakerUiState, DispatchPermit, EscalationBreaker, ProbeStop};
use crate::perf::{TurnClock, TurnPath, TurnTiming};
use crate::tool_tiers::{self, ToolTiers};
use crate::logging;
use crate::platform::{Capture, HotkeyKind, PlatformEvent};
use crate::platform::win;
use crate::fastpath::{RequestTemplate, ToolTimings};
use crate::header::{HeaderSelection, header_selector_row};
use crate::provider::{ChatParams, Provider, ProviderEvent};
use crate::secrets;
use crate::store::ConversationStore;
use crate::stream::{TextUpdate, apply as apply_text_update};
use crate::tools::{self, ToolContext};
use crate::tool_loop::{self, FailureSignature, RepeatFailureGuard, ToolLoopStep};
use crate::trace::{self, GateTrace, RoutingTrace};
use crate::{flm, update};

/// Key under which the optional local-endpoint bearer token is stored.
pub const API_KEY_SECRET: &str = "backend_api_key";
/// Key under which the optional escalation bearer token is stored.
pub const ESCALATION_API_KEY_SECRET: &str = "escalation_api_key";
const INPUT_ID: &str = "saccade-input";
const MAX_ATTACHMENTS: usize = 4;
/// Sent automatically by the "solve this problem" hotkey together with the
/// captured screenshot.
const SOLVE_PROMPT: &str = "Solve this problem. Show the steps clearly, then state the final answer. If part of the problem is unreadable, say what you read instead of guessing.";

/// Per-role "Test endpoint" button state in Settings.
enum EndpointTestState {
    Running,
    Done(EndpointTestReport),
}

#[derive(Default)]
struct EndpointTestStates {
    primary: Option<EndpointTestState>,
    escalation: Option<EndpointTestState>,
    decision: Option<EndpointTestState>,
}

impl EndpointTestStates {
    fn slot(&self, role: EndpointRole) -> &Option<EndpointTestState> {
        match role {
            EndpointRole::Primary => &self.primary,
            EndpointRole::Escalation => &self.escalation,
            EndpointRole::Decision => &self.decision,
        }
    }
    fn set(&mut self, role: EndpointRole, state: Option<EndpointTestState>) {
        match role {
            EndpointRole::Primary => self.primary = state,
            EndpointRole::Escalation => self.escalation = state,
            EndpointRole::Decision => self.decision = state,
        }
    }
}

fn endpoint_test_text(state: &Option<EndpointTestState>) -> Option<String> {
    match state {
        None => None,
        Some(EndpointTestState::Running) => Some("Testing endpoint…".to_string()),
        Some(EndpointTestState::Done(rep)) => Some(endpoint_test::summary_lines(rep).join("\n")),
    }
}

enum UiEvent {
    Platform(PlatformEvent),
    /// `generation` ties every provider event to the request that produced it;
    /// events from an older generation are dropped instead of touching the
    /// current response buffer.
    Provider { generation: u64, ev: ProviderEvent },
    Models(Result<Vec<String>, String>),
    ToolDone {
        id: String,
        result: Result<String, String>,
    },
    /// FastFlowLM answered on the backend port: refresh the model list.
    BackendReady,
    /// A manual or automatic FastFlowLM start/restart is running (or finished).
    BackendBusy(bool),
    /// A newer release was downloaded and is ready to be swapped in.
    UpdateReady { version: String, file: PathBuf },
    /// Status text from a manual update check.
    UpdateStatus(String),
    /// Background status notice (FastFlowLM startup, etc.).
    Notice(String),
    /// FastFlowLM could not start: the message includes the actual FLM error
    /// output (shown in red in the header, not just the faint status line).
    BackendError(String),
    /// One event from an escalated streaming request.
    Escalation { generation: u64, ev: EscEvent },
    /// Decision-gate outcome for a freshly sent turn.
    Decision {
        generation: u64,
        report: GateReport,
        cache: ProbeCache,
    },
    /// Settings "Test endpoint" result (runs off the UI thread).
    EndpointTest {
        role: EndpointRole,
        report: EndpointTestReport,
    },
}

/// Arguments recorded next to the instance file / used when restarting.
fn instance_file() -> PathBuf {
    config::data_dir().join("instance.txt")
}

fn write_instance_file() -> std::io::Result<()> {
    let dir = config::data_dir();
    std::fs::create_dir_all(&dir)?;
    let exe = std::env::current_exe().unwrap_or_default();
    let hidden = std::env::args().any(|a| a == "--hidden");
    let content = format!(
        "{}\n{}\n{}\n{}\n",
        std::process::id(),
        exe.display(),
        env!("CARGO_PKG_VERSION"),
        if hidden { "--hidden" } else { "" }
    );
    std::fs::write(instance_file(), content)
}

struct InstanceInfo {
    pid: u32,
    exe: String,
    version: String,
    args: String,
}

fn read_instance_file() -> Option<InstanceInfo> {
    let text = std::fs::read_to_string(instance_file()).ok()?;
    let mut lines = text.lines();
    let pid = lines.next()?.trim().parse().ok()?;
    let exe = lines.next()?.trim().to_string();
    let version = lines.next()?.trim().to_string();
    let args = lines.next().unwrap_or("").trim().to_string();
    if exe.is_empty() {
        return None;
    }
    Some(InstanceInfo { pid, exe, version, args })
}

/// Remove leftovers from an earlier self-update.
fn clean_update_leftovers() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["saccade.old.exe", "saccade.update.exe"] {
                let _ = std::fs::remove_file(dir.join(name));
            }
        }
    }
}

fn spawn_instance(exe: &std::path::Path, args: &[String]) -> Result<(), String> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn().map(|_| ()).map_err(|e| format!("could not start {}: {e}", exe.display()))
}

/// One FastFlowLM start (or restart) pass, run on a background thread.
///
/// Start: if something already answers on the backend URL, just report ready;
/// otherwise launch `flm serve <model>` when no FLM process exists and wait up
/// to 2 minutes for the port. Restart: stop the running FLM process(es) first,
/// wait for the backend port to be released, then launch again. Every outcome
/// is reported through `tx` so the UI can show the real FLM error output.
fn run_flm_action(backend: config::BackendConfig, restart: bool, tx: &Sender<UiEvent>) {
    let base_url = backend.base_url.clone();
    let log_path = config::log_dir().join("flm.log");

    if restart {
        let hint = flm::exe_hint(&backend);
        let extra = [hint.clone()];
        let running = win::flm_processes(&extra);
        for pid in &running {
            logging::info(&format!("FastFlowLM restart: stopping pid {pid}"));
            if !win::kill_process(*pid) {
                logging::warn(&format!("FastFlowLM restart: could not terminate pid {pid}"));
            }
        }
        if !running.is_empty() {
            let _ = tx.send(UiEvent::Notice(format!(
                "Stopping FastFlowLM ({} process{})…",
                running.len(),
                if running.len() == 1 { "" } else { "es" }
            )));
            for _ in 0..60 {
                std::thread::sleep(Duration::from_millis(100));
                if win::flm_processes(&extra).is_empty() {
                    break;
                }
            }
            if !win::flm_processes(&extra).is_empty() {
                let _ = tx.send(UiEvent::BackendError(
                    "FastFlowLM could not be stopped: the old process is still running. \
                     Close it manually (Task Manager), then press Restart again."
                        .into(),
                ));
                return;
            }
        }
        // Wait for the stopped server to release its port before launching the
        // replacement, so the new process does not fail with "port in use".
        for _ in 0..50 {
            if !flm::backend_listening(&base_url, 250) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if flm::backend_listening(&base_url, 300) {
            let _ = tx.send(UiEvent::BackendError(format!(
                "FastFlowLM was stopped, but something is still listening on the backend URL {base_url}. \
                 Close the other program using that port or change the backend URL/port in Settings."
            )));
            return;
        }
    } else if flm::backend_listening(&base_url, 300) {
        let _ = tx.send(UiEvent::BackendReady);
        let _ = tx.send(UiEvent::Notice("FastFlowLM is already running.".into()));
        return;
    }

    // A running FLM process may still be loading; only launch when none exists.
    let mut child = None;
    let mut launch_offset = 0u64;
    let mut spawn_call_ms = 0.0f64;
    let mut spawned_at: Option<Instant> = None;
    if !win::flm_process_running() {
        let launch = match flm::build_launch(&backend) {
            Ok(l) => l,
            Err(e) => {
                // Config-level problem: nothing was launched, report the exact
                // reason (it names the offending token/option).
                let _ = tx.send(UiEvent::BackendError(format!(
                    "FastFlowLM was not started: {e}"
                )));
                return;
            }
        };
        for note in &launch.notes {
            logging::info(&format!("FastFlowLM launch normalization: {note}"));
        }
        logging::info(&format!("FastFlowLM launch: {}", launch.command_line()));
        launch_offset = flm::log_offset(&log_path);
        let spawn_t0 = Instant::now();
        let spawn_result = flm::spawn_flm(&launch, &log_path);
        spawn_call_ms = spawn_t0.elapsed().as_secs_f64() * 1000.0;
        match spawn_result {
            Ok(c) => {
                child = Some(c);
                spawned_at = Some(Instant::now());
                let _ = tx.send(UiEvent::Notice(format!(
                    "Starting FastFlowLM: {}", launch.command_line()
                )));
            }
            Err(e) => {
                let detail = flm::read_launch_error(&log_path, launch_offset);
                let msg = match detail {
                    Some(d) => format!("FastFlowLM could not be started: {e} — {d}"),
                    None => format!("FastFlowLM could not be started: {e}"),
                };
                let _ = tx.send(UiEvent::BackendError(msg));
                return;
            }
        }
    }
    let mut polls = 0u32;
    for _ in 0..240 {
        std::thread::sleep(Duration::from_millis(500));
        polls += 1;
        if flm::backend_listening(&base_url, 300) {
            if let Some(t0) = spawned_at {
                // Startup phase timing (spawn call + wait until the port accepts
                // connections). Lets input-latency spikes be aligned with launch.
                logging::info(&format!(
                    "FastFlowLM launch timing: at={} spawn_call_ms={:.1} port_ready_ms={:.0} polls={polls}",
                    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ"),
                    spawn_call_ms,
                    t0.elapsed().as_secs_f64() * 1000.0,
                ));
            }
            let _ = tx.send(UiEvent::BackendReady);
            return;
        }
        if let Some(c) = child.as_mut() {
            if let Ok(Some(status)) = c.try_wait() {
                let code = status
                    .code()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".into());
                let detail = flm::read_launch_error(&log_path, launch_offset)
                    .unwrap_or_else(|| "no output was written to the log".into());
                let _ = tx.send(UiEvent::BackendError(format!(
                    "FastFlowLM exited with code {code} while starting: {detail} (log: {})",
                    log_path.display()
                )));
                return;
            }
        }
    }
    let _ = tx.send(UiEvent::Notice(format!(
        "FastFlowLM is still loading after 2 minutes; see {}",
        log_path.display()
    )));
}

/// Another Saccade holds the single-instance mutex. Either this build is newer
/// (replace the running copy, then start it) or it is the same/older build
/// (just bring the running window to the front). Never returns.
fn second_instance_handoff() -> ! {
    let my_version = env!("CARGO_PKG_VERSION");
    if let Some(info) = read_instance_file() {
        let target = std::path::Path::new(&info.exe);
        if update::is_newer(my_version, &info.version) && target.is_file() {
            // Newer downloaded build: ask the running instance to exit, then
            // overwrite its executable and start it.
            win::signal_running_instance(true);
            if !win::wait_process_exit(info.pid, 15000) {
                win::kill_process(info.pid);
                let _ = win::wait_process_exit(info.pid, 5000);
            }
            let me = std::env::current_exe().unwrap_or_else(|_| target.to_path_buf());
            if let Err(e) = update::install_update(&me, target) {
                let detail = format!("Saccade update hand-off failed: {e}");
                eprintln!("{detail}");
                let _ = std::fs::write(config::log_dir().join("update-error.txt"), &detail);
                std::process::exit(1);
            }
            let mut args: Vec<String> = Vec::new();
            if info.args.contains("--hidden") {
                args.push("--hidden".into());
            }
            args.push("--wait-instance".into());
            let _ = spawn_instance(target, &args);
        } else {
            // Same or older build: raise the running window and step aside.
            win::signal_running_instance(false);
        }
    } else {
        win::signal_running_instance(false);
    }
    std::process::exit(0);
}

pub fn run(hidden: bool) -> eframe::Result {
    let config_path = config::config_path();
    let (config, warn) = Config::load(&config_path);
    logging::init(
        config::log_dir(),
        config.logging.enabled,
        config.logging.max_bytes,
    );

    // Single instance. A second launch either takes over from an older build
    // (replace its .exe and restart it) or raises the running window. The
    // updater's relaunch passes --wait-instance so it can wait for the old
    // process to release the mutex.
    let wait_instance = std::env::args().any(|a| a == "--wait-instance");
    let mut owns_instance = win::acquire_single_instance();
    if !owns_instance && wait_instance {
        for _ in 0..150 {
            std::thread::sleep(Duration::from_millis(100));
            if win::acquire_single_instance() {
                owns_instance = true;
                break;
            }
        }
    }
    if !owns_instance {
        second_instance_handoff();
    }
    clean_update_leftovers();
    let _ = write_instance_file();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(crate::APP_NAME)
            .with_app_id("saccade")
            .with_inner_size([config.ui.width, config.ui.max_height.min(900.0)])
            .with_min_inner_size([320.0, 240.0])
            .with_visible(!hidden)
            .with_icon(crate::brand::icon_data(64))
            .with_always_on_top(),
        ..Default::default()
    };
    let warn2 = warn.clone();
    eframe::run_native(
        crate::APP_NAME,
        options,
        Box::new(move |cc| {
            Ok(Box::new(SaccadeApp::new(
                &cc.egui_ctx,
                config,
                warn2,
                hidden,
            )))
        }),
    )
}

/// Turnaround timing for the tool-call turn currently in progress, from the
/// "tool-call stream chunk finished" instant through the next POST.
#[derive(Clone, Debug)]
struct ToolTurnTiming {
    ready_at: Instant,
    parse_dispatch_ms: f64,
    exec_ms: f64,
    external_wait_ms: f64,
    async_started: Option<Instant>,
    tools: Vec<String>,
}

/// The image viewer window: shows the exact decoded attachment the model
/// received, keyed like the thumbnail texture cache.
struct ImagePreview {
    att: ImageAttachment,
}

/// Cheap identity for a thumbnail/viewer texture: the fields plus the ends of
/// the base64 payload, so full images do not have to be hashed every frame.
fn image_key(im: &ImageAttachment) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    im.mime.hash(&mut h);
    im.width.hash(&mut h);
    im.height.hash(&mut h);
    im.label.hash(&mut h);
    im.data_b64.len().hash(&mut h);
    let bytes = im.data_b64.as_bytes();
    let tail = bytes.len().saturating_sub(32);
    bytes.get(..32).hash(&mut h);
    bytes.get(tail..).hash(&mut h);
    h.finish()
}

fn preview_texture(
    cache: &mut HashMap<u64, egui::TextureHandle>,
    ctx: &egui::Context,
    im: &ImageAttachment,
) -> Option<egui::TextureHandle> {
    let key = image_key(im);
    if let Some(tex) = cache.get(&key) {
        return Some(tex.clone());
    }
    let rgba = attachments::decode_to_rgba(im)?;
    let color = egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    );
    let tex = ctx.load_texture(format!("image-{key:016x}"), color, egui::TextureOptions::LINEAR);
    cache.insert(key, tex.clone());
    Some(tex)
}

fn attachment_kb(im: &ImageAttachment) -> usize {
    // base64 is 4 chars per 3 bytes.
    (im.data_b64.len() * 3 / 4) / 1024
}

/// Draw a clickable thumbnail constrained to `max`; returns true when clicked.
fn image_thumb_max(
    cache: &mut HashMap<u64, egui::TextureHandle>,
    ui: &mut egui::Ui,
    im: &ImageAttachment,
    max: egui::Vec2,
) -> bool {
    match preview_texture(cache, ui.ctx(), im) {
        Some(tex) => ui
            .add(
                egui::Image::new(&tex)
                    .max_size(max)
                    .sense(egui::Sense::click()),
            )
            .on_hover_text("Click to see the exact image the model received")
            .clicked(),
        None => false,
    }
}

/// A validated, user-approved typing request waiting for the next frame.
struct PendingType {
    id: String,
    args: tools::TypeTextArgs,
}

/// Which backend the current turn (or sticky session) is using.
#[derive(Clone, Debug, PartialEq)]
enum Route {
    Local(LocalRoute),
    Escalated,
}

/// Overrides for a local FLM request. Default = the configured front-end model.
#[derive(Clone, Debug, Default, PartialEq)]
struct LocalRoute {
    model_override: Option<String>,
    /// Fallback requests run with thinking enabled.
    force_think: bool,
    max_tokens_override: Option<u32>,
    /// Source tag shown on the assistant message (fallback only).
    tag: Option<String>,
    /// Primary tool tier for this turn (pre-cached schema blob).
    tier: ToolTier,
    /// Strip the escalation escape hatch from the tool set (breaker-open
    /// bypass and offline fallbacks must not bounce back to a down endpoint).
    suppress_escalate_tool: bool,
    /// Inline notice attached to the assistant placeholder.
    notice: Option<String>,
    /// Log-safe reason when this is a fallback to primary (breaker/offline/error).
    fallback_reason: Option<String>,
}

impl LocalRoute {
    fn normal() -> Self {
        Self::default()
    }
}

/// One-time overrides for a retried escalation (truncation recovery).
#[derive(Clone, Debug, Default)]
struct EscalationOverrides {
    max_tokens: Option<u32>,
    reasoning_effort: Option<String>,
}

/// Book-keeping for the escalated request in flight.
struct EscalationTurnInfo {
    started: Instant,
}

struct SaccadeApp {
    config: Config,
    config_path: PathBuf,
    store: ConversationStore,
    conv: Conversation,
    rt: tokio::runtime::Runtime,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,
    visible: bool,
    input: String,
    attachments: Vec<ImageAttachment>,
    focus_input: bool,
    busy: bool,
    stream_msg: Option<usize>,
    stream_abort: Option<tokio::task::AbortHandle>,
    /// Generation counter for streamed generations. Bumped when a request
    /// starts or is cancelled; late events from earlier generations are ignored.
    stream_generation: u64,
    status: Option<String>,
    error: Option<String>,
    show_settings: bool,
    settings_tab: usize,
    settings_draft: Option<Config>,
    api_key_draft: String,
    escalation_api_key_draft: String,
    endpoint_tests: EndpointTestStates,
    show_history: bool,
    history_query: String,
    md_cache: CommonMarkCache,
    /// Source id → URL, collected from research tool outputs ([S1] … https://…).
    sources: HashMap<String, String>,
    queued_tools: VecDeque<ToolCall>,
    pending_confirm: Option<ToolCall>,
    awaiting_async_tool: Option<ToolCall>,
    /// Tool call id of an approved `capture_screen` whose capture runs at the
    /// start of the next frame, after the window has been hidden.
    pending_screen_capture: Option<String>,
    /// Approved `type_text` call: runs at the start of the next frame so the
    /// window can step aside while the text is typed into the selected box.
    pending_type: Option<PendingType>,
    tool_round: usize,
    /// True while the single final no-tool synthesis request is in flight.
    synthesis_turn: bool,
    /// Notice (own line under the answer) for a capped or early-stopped loop.
    synthesis_notice: Option<String>,
    /// Signature context `(tool name, arguments)` for the tool currently
    /// executing, used when its result comes back as an error.
    active_tool: Option<(String, String)>,
    /// Stuck-loop guard for repeated identical failing tool calls in this turn.
    tool_failure_guard: RepeatFailureGuard,
    /// Set by the failure guard so the dispatch loop starts final synthesis
    /// instead of another tool-capable request: `(notice, log reason)`.
    pending_loop_stop: Option<(String, String)>,
    prev_window: Option<isize>,
    /// Window the user was looking at when Saccade last opened (or the last
    /// foreign foreground window), used to target screenshots. Cleared when a
    /// tool opens a new window so the next capture checks the actual screen.
    capture_hint: Option<isize>,
    quitting: bool,
    /// Cached HTTP client for the current backend URL (rebuilt on settings change).
    provider: Option<(String, Arc<Provider>)>,
    /// Models reported by the backend's /models endpoint.
    models: Vec<String>,
    models_loading: bool,
    models_error: Option<String>,
    /// Per-turn/request stopwatch for the `enter->first token` latency. Reset
    /// at the start of every turn, retry and request so TTFT never accumulates
    /// across the session.
    turn_clock: TurnClock,
    /// Whether the first streamed token latency has been logged for this turn.
    first_token_logged: bool,
    /// Decode speed reported by the backend for the most recent response
    /// (`decoding_speed_tps`), shown as the header TPS marker.
    last_tps: Option<f64>,
    /// Live stream estimate: start of the first text delta and how many
    /// characters of answer have arrived since (roughly 4 characters a token).
    stream_started: Option<Instant>,
    stream_chars: u64,
    /// Re-entrancy guard for synchronous tool dispatch: a tool that finishes
    /// inline calls back into `process_tools`, which must not start a second
    /// request while the outer dispatch loop is still running.
    tool_dispatch_active: bool,
    /// Re-assert foreground on the frame after the window is shown.
    raise_pending: bool,
    /// A FastFlowLM start/restart is in progress (disables the backend buttons).
    backend_busy: bool,
    /// Cached request skeleton (static system prompt, tool schemas, params);
    /// rebuilt only when one of those inputs changes.
    template_cache: Option<(String, RequestTemplate)>,
    /// Instrumentation for the tool-call turn in progress.
    tool_turn: Option<ToolTurnTiming>,
    /// Last time the user interacted with the chat (send, turn finished, the
    /// window was shown or hidden). An idle gap longer than
    /// `ui.new_chat_after_minutes` starts a new conversation on the next chat.
    last_activity: Instant,
    /// Thumbnail textures for attached/captured images, built on first use.
    image_textures: HashMap<u64, egui::TextureHandle>,
    /// Full-size viewer for the exact image the model received.
    image_viewer: Option<ImagePreview>,
    /// Estimated section sizes of the request currently in flight, logged
    /// beside FLM's reported usage when the response finishes.
    request_estimate: Option<crate::chat::SectionEstimate>,
    request_body_bytes: usize,
    /// Current turn's backend: the primary backend or the escalation backend.
    route: Route,
    /// Interactions so far with the current user turn's max-1 auto escalation.
    escalation_attempted: bool,
    /// Local fallback already ran for this turn (no fallback loop).
    fallback_attempted: bool,
    /// Any content/reasoning text streamed by the escalated request.
    escalation_partial: bool,
    /// One-time retry overrides (higher max_tokens / lower effort).
    escalation_overrides: Option<EscalationOverrides>,
    /// Cached escalated HTTP client keyed by base URL.
    /// Timing for the escalated request in flight.
    escalation_turn: Option<EscalationTurnInfo>,
    /// Whether the in-flight escalation attempt is the single half-open probe.
    escalation_is_probe: bool,
    /// Set by "Retry on <escalation>": the next attempt bypasses an open cooldown.
    escalation_manual_probe: bool,
    /// Last decision-gate probe report (readiness cache owned by the UI thread).
    decision_cache: ProbeCache,
    /// Cached per-tier tool blobs, rebuilt on config/mode change.
    tool_tiers_cache: Option<(String, Arc<ToolTiers>)>,
    /// Escalation breaker + background probe task, keyed by endpoint config.
    breaker: Option<(String, Arc<EscalationBreaker>, ProbeStop)>,
    breaker_ui_rx: Option<tokio::sync::watch::Receiver<BreakerUiState>>,
    /// Tier upgrades used in the current user turn.
    tier_upgrades_used: u32,
    /// Escalations used in the current user turn.
    escalations_used: u32,
    /// Gate evaluation (or skip reason) for the current user turn; copied onto
    /// each assistant message trace in that turn.
    turn_gate: Option<GateTrace>,
    /// Hop chain accumulated during the current user turn (retries, tier
    /// upgrades, escalation, fallbacks, return_to_primary).
    turn_hops: Vec<String>,
}

fn apply_theme(ctx: &egui::Context, theme: ThemeMode) {
    let pref = match theme {
        ThemeMode::Dark => egui::ThemePreference::Dark,
        ThemeMode::Light => egui::ThemePreference::Light,
        ThemeMode::System => egui::ThemePreference::System,
    };
    design::apply_theme(ctx, pref);
}

/// Map an escalation error class onto a breaker `FailReason`. Client-side 4xx
/// rejections do not trip the breaker (the endpoint is obviously reachable).
fn kind_to_fail_reason(kind: EscErrorKind) -> Option<remote_health::FailReason> {
    use remote_health::FailReason as F;
    match kind {
        EscErrorKind::Unreachable => Some(F::ConnectRefused),
        EscErrorKind::Http5xx => Some(F::Http5xx(500)),
        EscErrorKind::Http4xx => None,
        EscErrorKind::FirstTokenTimeout => Some(F::FirstTokenTimeout),
        EscErrorKind::RequestTimeout => Some(F::StreamIdleTimeout),
        EscErrorKind::StreamIdleTimeout => Some(F::StreamIdleTimeout),
        EscErrorKind::StreamError => Some(F::StreamIdleTimeout),
    }
}

fn split_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Edit an `Option<String>` with an empty value meaning `None`.
fn opt_text(ui: &mut egui::Ui, value: &mut Option<String>, hint: &str) {
    let mut s = value.clone().unwrap_or_default();
    if ui
        .add(egui::TextEdit::singleline(&mut s).hint_text(hint))
        .changed()
    {
        *value = if s.is_empty() { None } else { Some(s) };
    }
}

impl SaccadeApp {
    fn new(ctx: &egui::Context, config: Config, warn: Option<String>, hidden: bool) -> Self {
        // Captures read the screen, so Saccade's own show/hide must never be
        // animated: a DWM fade is what showed up as a translucent ghost of the
        // window inside the shot.
        win::forbid_own_window_transitions();
        let config_path = config::config_path();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (tx, rx) = channel::<UiEvent>();

        // Global hotkeys + tray live on a dedicated Win32 message thread.
        let mut shortcuts = Vec::new();
        let mut shortcut_errors = Vec::new();
        for (kind, text) in [
            (HotkeyKind::Open, &config.shortcuts.open),
            (HotkeyKind::Screenshot, &config.shortcuts.screenshot),
            (HotkeyKind::Region, &config.shortcuts.region),
            (HotkeyKind::SelectText, &config.shortcuts.selection),
            (HotkeyKind::Solve, &config.shortcuts.solve),
        ] {
            match crate::shortcuts::parse_shortcut(text) {
                Ok(sc) => shortcuts.push((kind, sc)),
                Err(e) => shortcut_errors.push(format!(
                    "Shortcut `{text}` is invalid ({e}); that hotkey is not registered. Fix it in Settings."
                )),
            }
        }
        for msg in &shortcut_errors {
            logging::warn(msg);
        }
        let tx_platform = tx.clone();
        let ctx_platform = ctx.clone();
        let platform_result = win::spawn_platform_thread(
            shortcuts,
            true,
            move |ev| {
                let _ = tx_platform.send(UiEvent::Platform(ev));
                ctx_platform.request_repaint();
            },
        );

        let store = ConversationStore::new(config::conversations_dir())
            .with_ephemeral(config.history.ephemeral)
            .with_retention_days(config.history.retention_days);
        if !config.history.ephemeral {
            store.purge_expired();
        }
        let api_key = secrets::get(API_KEY_SECRET);
        let escalation_api_key = secrets::get(ESCALATION_API_KEY_SECRET);
        let mut cfg = config;
        cfg.backends.primary.api_key = api_key.clone();
        cfg.backends.escalation.api_key = escalation_api_key.clone();
        apply_theme(ctx, cfg.ui.theme);

        let mut status = None;
        if let Some(w) = warn {
            status = Some(w);
        }
        let mut start_visible = !hidden;
        if let Err(e) = platform_result {
            status = Some(format!("Hotkeys/tray unavailable: {e}"));
            // A hidden start with no tray would be unreachable; show the window.
            start_visible = true;
        } else {
            // Surface misconfigured shortcuts in the window instead of only
            // printing to a console that a GUI app does not have.
            for msg in shortcut_errors {
                win::dispatch(PlatformEvent::Notice(msg));
            }
        }

        // Bring the window to the front when a second launch asks the running
        // instance to show itself.
        let tx_sig = tx.clone();
        let ctx_sig = ctx.clone();
        win::spawn_instance_listener(move || {
            let _ = tx_sig.send(UiEvent::Platform(PlatformEvent::TrayShow));
            ctx_sig.request_repaint();
        });

        let mut app = Self {
            config: cfg,
            config_path,
            store,
            conv: Conversation::new(),
            rt,
            tx,
            rx,
            visible: start_visible,
            input: String::new(),
            attachments: Vec::new(),
            focus_input: start_visible,
            busy: false,
            stream_msg: None,
            stream_abort: None,
            stream_generation: 0,
            status,
            error: None,
            show_settings: false,
            settings_tab: 0,
            settings_draft: None,
            api_key_draft: api_key.unwrap_or_default(),
            escalation_api_key_draft: escalation_api_key.unwrap_or_default(),
            endpoint_tests: EndpointTestStates::default(),
            show_history: false,
            history_query: String::new(),
            md_cache: CommonMarkCache::default(),
            sources: HashMap::new(),
            queued_tools: VecDeque::new(),
            pending_confirm: None,
            awaiting_async_tool: None,
            pending_screen_capture: None,
            pending_type: None,
            tool_round: 0,
            synthesis_turn: false,
            synthesis_notice: None,
            active_tool: None,
            tool_failure_guard: RepeatFailureGuard::default(),
            pending_loop_stop: None,
            prev_window: None,
            capture_hint: None,
            quitting: false,
            provider: None,
            models: Vec::new(),
            models_loading: false,
            models_error: None,
            turn_clock: TurnClock::default(),
            first_token_logged: false,
            tool_dispatch_active: false,
            last_tps: None,
            stream_started: None,
            stream_chars: 0,
            raise_pending: false,
            backend_busy: false,
            template_cache: None,
            tool_turn: None,
            last_activity: Instant::now(),
            image_textures: HashMap::new(),
            image_viewer: None,
            request_estimate: None,
            request_body_bytes: 0,
            route: Route::Local(LocalRoute::normal()),
            escalation_attempted: false,
            fallback_attempted: false,
            escalation_partial: false,
            escalation_overrides: None,
            escalation_turn: None,
            escalation_is_probe: false,
            escalation_manual_probe: false,
            decision_cache: ProbeCache::default(),
            tool_tiers_cache: None,
            breaker: None,
            breaker_ui_rx: None,
            tier_upgrades_used: 0,
            escalations_used: 0,
            turn_gate: None,
            turn_hops: Vec::new(),
        };
        // A fresh conversation is restored only if the user asks (History).
        app.status = app.status.take();
        app.start_flm_backend(ctx);
        if app.config.tools.enabled {
            // Warm the bundled Python + SymPy extraction in the background so
            // the first `sympy` tool call does not wait for it.
            std::thread::spawn(|| match crate::bundled_python::ensure_bundle() {
                Ok(dir) => logging::info(&format!("bundled Python ready: {}", dir.display())),
                Err(e) => logging::warn(&format!("bundled Python unavailable: {e}")),
            });
        }
        app.refresh_models(ctx);
        // Start the escalation breaker's background probe (if enabled) so the
        // header pill and the cached address are ready before the first hop.
        let _ = app.escalation_breaker();
        app.start_update_check(ctx, false);
        app
    }

    /// Cached pre-serialized tool tiers for the current config/mode. Rebuilt
    /// atomically only when the tier config, tools toggle, research mode or
    /// escalation availability changes.
    fn tool_tiers(&mut self) -> Arc<ToolTiers> {
        let tools_enabled = self.config.tools.enabled;
        let esc_avail = self.config.backends.escalation.enabled;
        let key = format!(
            "{:?}\u{1f}{}\u{1f}{:?}\u{1f}{}\u{1f}{}",
            self.config.routing.tool_tiers,
            tools_enabled,
            self.config.research.mode,
            esc_avail,
            self.config.routing.max_tier_upgrades_per_turn,
        );
        if let Some((k, t)) = &self.tool_tiers_cache {
            if *k == key {
                return Arc::clone(t);
            }
        }
        let mut all = Vec::new();
        if tools_enabled {
            all.extend(tools::specs_for(&self.config.tools));
            if self.config.research.mode != config::SearchMode::Offline {
                all.extend(crate::research::specs());
            }
        }
        let t = Arc::new(ToolTiers::build(
            &self.config.routing,
            &all,
            tools_enabled,
            esc_avail,
        ));
        self.tool_tiers_cache = Some((key, Arc::clone(&t)));
        t
    }

    /// Escalation circuit breaker + background recovery probe. Rebuilt when
    /// the escalation endpoint or breaker settings change; disabled escalation
    /// returns None (no probe task runs).
    fn escalation_breaker(&mut self) -> Option<Arc<EscalationBreaker>> {
        let esc = self.config.backends.escalation.clone();
        if !esc.enabled {
            if let Some((_, _, stop)) = self.breaker.take() {
                stop.stop();
            }
            return None;
        }
        let host = escalation::host_of(&esc.base_url);
        let key = format!(
            "{}\u{1f}{}\u{1f}{:?}\u{1f}{}",
            esc.base_url, esc.chat_path, self.config.routing.breaker, esc.connect_timeout_ms
        );
        if let Some((k, b, _)) = &self.breaker {
            if *k == key {
                return Some(Arc::clone(b));
            }
        }
        if let Some((_, _, stop)) = self.breaker.take() {
            stop.stop();
        }
        let chat_url = config::escalation_chat_url(&esc);
        let resolved = remote_health::resolve_host(&chat_url);
        let b = EscalationBreaker::new(
            self.config.routing.breaker.clone(),
            host,
            resolved,
            esc.connect_timeout_ms,
        );
        self.breaker_ui_rx = Some(b.subscribe());
        let stop = ProbeStop::new();
        let wake = Arc::new(tokio::sync::Notify::new());
        let models_url = config::escalation_models_url(&esc);
        let pb = Arc::clone(&b);
        let stop2 = stop.clone();
        let interval = self.config.routing.breaker.probe_interval_ms;
        let timeout = self.config.routing.breaker.probe_timeout_ms;
        self.rt.spawn(async move {
            remote_health::spawn_escalation_probe(pb, models_url, interval, timeout, stop2, wake).await;
        });
        self.breaker = Some((key, Arc::clone(&b), stop));
        Some(b)
    }

    /// Latest breaker state for the header pill (if escalation is enabled).
    fn breaker_state(&self) -> Option<BreakerUiState> {
        if !self.config.backends.escalation.enabled {
            return Some(BreakerUiState::Disabled);
        }
        self.breaker_ui_rx.as_ref().map(|rx| rx.borrow().clone())
    }

    /// Run the pre-routing decision gate off the UI thread.
    fn start_decision_gate(
        &mut self,
        ctx: &egui::Context,
        dec: config::DecisionConfig,
        esc: config::EscalationConfig,
    ) {
        let generation = self.stream_generation;
        let mut cache = self.decision_cache.clone();
        let messages = self.conv.messages.clone();
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        self.busy = true;
        self.status = Some("Routing…".into());
        self.rt.spawn(async move {
            let report = decision::run_gate(&dec, &esc, &mut cache, &messages, false).await;
            let _ = tx.send(UiEvent::Decision { generation, report, cache });
            ctx2.request_repaint();
        });
    }

    /// Act on the decision gate's answer: escalate, stay primary, or degrade to
    /// primary with the full tier while keeping the escalation tool attached.
    fn handle_decision(
        &mut self,
        generation: u64,
        report: GateReport,
        cache: ProbeCache,
        ctx: &egui::Context,
    ) {
        if generation != self.stream_generation {
            return;
        }
        self.decision_cache = cache;
        logging::info(&decision::log_gate(&report));
        self.turn_gate = Some(trace::gate_from_report(
            &self.config.routing.decision,
            &self.config.backends.escalation,
            &report,
        ));
        let tier = report.result.tool_tier.unwrap_or(ToolTier::Full);
        match report.action {
            GateAction::Escalate => {
                if let Some(effort) = report.result.initial_effort.clone() {
                    if self.config.backends.escalation.pin_effort_per_session {
                        self.conv.escalation.pinned_reasoning_effort = Some(effort);
                    }
                }
                let prob = report
                    .result
                    .needs_escalation
                    .map(|p| format!("p={p:.2}"))
                    .unwrap_or_else(|| "p=-".into());
                self.begin_escalation("decision_gate", &prob);
                self.start_request(ctx);
            }
            GateAction::Primary => {
                self.route = Route::Local(LocalRoute {
                    tier,
                    ..LocalRoute::normal()
                });
                self.start_request(ctx);
            }
            GateAction::BreakerSkip => {
                self.route = Route::Local(LocalRoute {
                    tier: ToolTier::Full,
                    suppress_escalate_tool: true,
                    ..LocalRoute::normal()
                });
                self.start_request(ctx);
            }
            GateAction::DegradeFull => {
                self.route = Route::Local(LocalRoute {
                    tier: ToolTier::Full,
                    ..LocalRoute::normal()
                });
                self.start_request(ctx);
            }
        }
    }

    /// Make sure FastFlowLM is running with the configured model loaded: if the
    /// backend port is silent and no FLM process exists, launch `flm serve
    /// <model>` hidden in the background and wait (up to 2 minutes) for it. Runs
    /// on its own thread so startup and hotkeys are never blocked.
    fn start_flm_backend(&self, ctx: &egui::Context) {
        if !self.config.backends.primary.auto_start {
            return;
        }
        self.launch_flm_backend(self.config.backends.primary.clone(), false, ctx);
    }

    /// Manual Start / Restart (header button and Settings buttons): works
    /// regardless of `backend.auto_start`, uses `backend` (so unsaved Settings
    /// edits apply), and a restart stops the running FLM process first.
    fn manual_flm_action(&mut self, backend: config::BackendConfig, restart: bool, ctx: &egui::Context) {
        if self.backend_busy {
            return;
        }
        self.backend_busy = true;
        self.error = None;
        self.status = Some(if restart {
            "Restarting FastFlowLM…".into()
        } else {
            "Starting FastFlowLM…".into()
        });
        self.launch_flm_backend(backend, restart, ctx);
    }

    /// Run one FastFlowLM start/restart on a background thread. Progress and the
    /// outcome arrive as UiEvents.
    fn launch_flm_backend(&self, backend: config::BackendConfig, restart: bool, ctx: &egui::Context) {
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(UiEvent::BackendBusy(true));
            ctx.request_repaint();
            run_flm_action(backend, restart, &tx);
            let _ = tx.send(UiEvent::BackendBusy(false));
            ctx.request_repaint();
        });
    }

    /// Check GitHub Releases for a newer build. `manual` surfaces "up to date"
    /// and errors in the status line; the startup check stays quiet unless an
    /// update is actually available.
    fn start_update_check(&self, ctx: &egui::Context, manual: bool) {
        if !manual && !self.config.ui.auto_update {
            return;
        }
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = async {
                let rel = update::fetch_latest().await?;
                if !update::is_newer(&rel.version, update::CURRENT_VERSION) {
                    return Ok(None);
                }
                let dest = update::staged_path(&config::updates_dir(), &rel.version);
                let written = update::download(&rel.asset_url, &dest).await?;
                if let Some(size) = rel.asset_size {
                    if size != written {
                        return Err(format!(
                            "update download size mismatch ({written} of {size} bytes)"
                        ));
                    }
                }
                Ok(Some((rel.version, dest)))
            }
            .await;
            match result {
                Ok(Some((version, file))) => {
                    let _ = tx.send(UiEvent::UpdateReady { version, file });
                }
                Ok(None) => {
                    if manual {
                        let _ = tx.send(UiEvent::UpdateStatus(format!(
                            "Saccade {} is up to date.",
                            update::CURRENT_VERSION
                        )));
                    }
                }
                Err(e) => {
                    if manual {
                        let _ = tx.send(UiEvent::UpdateStatus(format!("Update check: {e}")));
                    } else {
                        logging::info(&format!("update check skipped: {e}"));
                    }
                }
            }
            ctx.request_repaint();
        });
    }

    /// A newer release is downloaded: swap the running executable and restart.
    fn apply_update(&mut self, version: String, file: PathBuf) {
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                self.status = Some(format!("Update downloaded but current exe unknown: {e}"));
                return;
            }
        };
        if let Err(e) = update::install_update(&file, &exe) {
            self.status = Some(format!("Update failed: {e}"));
            return;
        }
        self.save_conversation();
        let mut args = Vec::new();
        if !self.visible {
            args.push("--hidden".to_string());
        }
        args.push("--wait-instance".to_string());
        match spawn_instance(&exe, &args) {
            Ok(()) => {
                logging::info(&format!("updated to {version}; restarting"));
                std::process::exit(0);
            }
            Err(e) => self.status = Some(format!("Updated to {version}, but restart failed: {e}")),
        }
    }

    /// HTTP client for the configured backend, reused across turns so a send
    /// does not pay client (and TLS) construction or DPAPI lookup every time.
    fn provider(&mut self) -> Result<Arc<Provider>, String> {
        let b = &self.config.backends.primary;
        let key = format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            b.base_url, b.chat_path, b.models_path, b.model,
            b.api_key_env.clone().unwrap_or_default(), b.connect_timeout_ms
        );
        if let Some((k, p)) = &self.provider {
            if *k == key {
                return Ok(Arc::clone(p));
            }
        }
        // The DPAPI-stored key is the legacy local-endpoint secret; it is only
        // used when the profile does not name an environment variable.
        let mut primary = self.config.backends.primary.clone();
        if primary.api_key_env.as_deref().map(str::trim).unwrap_or("").is_empty() {
            primary.api_key = primary.api_key.clone().or_else(|| secrets::get(API_KEY_SECRET));
        }
        let p = Arc::new(Provider::from_backend(&primary, primary.resolve_api_key())?);
        self.provider = Some((key, Arc::clone(&p)));
        Ok(p)
    }

    /// Ask the backend for its model list in the background.
    fn refresh_models(&mut self, ctx: &egui::Context) {
        if self.models_loading {
            return;
        }
        let provider = match self.provider() {
            Ok(p) => p,
            Err(e) => {
                self.models_error = Some(e);
                return;
            }
        };
        self.models_loading = true;
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        self.rt.spawn(async move {
            let result = provider.list_models().await;
            let _ = tx.send(UiEvent::Models(result));
            ctx2.request_repaint();
        });
    }

    // ----------------------------------------------------------------- event pump

    fn poll_events(&mut self, ctx: &egui::Context) {
        // Remember the window the user is actually in: if they click a text
        // box (or switch apps) after Saccade opened, later screen captures and
        // typing should target that window, not the one from launch.
        let fg = win::foreground_hwnd();
        if fg != 0 && self.visible && !win::is_own_window(fg) {
            self.remember_prev_window(fg);
        }
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiEvent::Platform(pe) => self.handle_platform(pe, ctx),
                UiEvent::Provider { generation, ev } => {
                    // Late events from an earlier (cancelled or superseded)
                    // request must never modify the current response.
                    if generation == self.stream_generation {
                        self.handle_provider(ev, ctx);
                    }
                }
                UiEvent::Escalation { generation, ev } => {
                    if generation == self.stream_generation {
                        self.handle_escalation(ev, ctx);
                    }
                }
                UiEvent::Decision { generation, report, cache } => {
                    self.handle_decision(generation, report, cache, ctx);
                }
                UiEvent::Models(result) => {
                    self.models_loading = false;
                    match result {
                        Ok(list) => {
                            self.models = list;
                            self.models_error = None;
                        }
                        Err(e) => {
                            self.models_error = Some(e);
                        }
                    }
                }
                UiEvent::ToolDone { id, result } => {
                    self.awaiting_async_tool = None;
                    let external_ms = crate::research::net::take_external_wait_us() as f64 / 1000.0;
                    if let Some(tt) = self.tool_turn.as_mut() {
                        tt.external_wait_ms += external_ms;
                        if let Some(started) = tt.async_started.take() {
                            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                            tt.exec_ms += (elapsed - external_ms).max(0.0);
                        }
                    }
                    self.finish_tool(id, result, ctx);
                }
                UiEvent::BackendReady => {
                    self.models_loading = false;
                    self.models_error = None;
                    // The backend may have been restarted on the same URL: rebuild
                    // the HTTP client so stale pooled connections are not reused.
                    self.provider = None;
                    self.refresh_models(ctx);
                }
                UiEvent::BackendBusy(busy) => {
                    self.backend_busy = busy;
                }
                UiEvent::UpdateReady { version, file } => {
                    self.apply_update(version, file);
                }
                UiEvent::EndpointTest { role, report } => {
                    self.endpoint_tests
                        .set(role, Some(EndpointTestState::Done(report)));
                }
                UiEvent::UpdateStatus(text) | UiEvent::Notice(text) => {
                    self.status = Some(text);
                }
                UiEvent::BackendError(text) => {
                    self.status = None;
                    self.error = Some(text);
                }
            }
        }
    }

    fn handle_platform(&mut self, ev: PlatformEvent, ctx: &egui::Context) {
        match ev {
            PlatformEvent::Hotkey(h) => {
                match h.kind {
                    HotkeyKind::Open => {
                        self.remember_prev_window(h.prev_hwnd);
                        self.show_window(ctx);
                    }
                    HotkeyKind::Screenshot => {
                        // Capture the window the user was actually looking at,
                        // with Saccade hidden, BEFORE showing the window again:
                        // the grab reads the screen, so a visible Saccade
                        // sitting over the target (or Saccade itself being the
                        // foreground window) would be captured instead.
                        let target = self.capture_target(h.prev_hwnd, h.prev_app.as_deref());
                        if let Some((hwnd, _)) = &target {
                            self.prev_window = Some(*hwnd);
                            self.capture_hint = Some(*hwnd);
                        }
                        let cap = target.and_then(|(hwnd, _)| self.grab_window(hwnd));
                        self.show_window(ctx);
                        self.attach_window_capture(cap, h.prev_app.as_deref());
                    }
                    HotkeyKind::Region => {
                        self.hide_window(ctx);
                        win::spawn_region_selector();
                    }
                    HotkeyKind::Solve => {
                        // One keystroke: fresh conversation, capture the window
                        // that had focus, ask, and send — no typing. Capture
                        // while Saccade is hidden (see Screenshot above).
                        let target = self.capture_target(h.prev_hwnd, h.prev_app.as_deref());
                        if let Some((hwnd, _)) = &target {
                            self.prev_window = Some(*hwnd);
                            self.capture_hint = Some(*hwnd);
                        }
                        let cap = target.and_then(|(hwnd, _)| self.grab_window(hwnd));
                        self.new_conversation(ctx);
                        self.show_window(ctx);
                        self.attach_window_capture(cap, h.prev_app.as_deref());
                        if self.attachments.is_empty() {
                            // Capture failed: leave the prompt in the box so the
                            // user can retry or attach something else.
                            self.input = SOLVE_PROMPT.to_string();
                        } else {
                            self.input = SOLVE_PROMPT.to_string();
                            self.send(ctx);
                        }
                    }
                    HotkeyKind::SelectText => {
                        // Capture before showing the window (showing it would
                        // steal the selection); show before attaching so an idle
                        // reset does not clear the captured text.
                        let captured = win::capture_selected_text();
                        self.show_window(ctx);
                        match captured {
                            Some(text) => {
                                if !self.input.is_empty() {
                                    self.input.push(' ');
                                }
                                self.input.push_str(text.trim());
                            }
                            None => {
                                self.status = Some("No selected text found in the foreground window.".into());
                            }
                        }
                    }
                }
            }
            PlatformEvent::RegionResult(cap) => {
                self.show_window(ctx);
                if let Some(cap) = cap {
                    self.attach_capture(&cap.image, &cap.label);
                }
            }
            PlatformEvent::SelectedText(text) => {
                self.show_window(ctx);
                if let Some(t) = text {
                    if !self.input.is_empty() {
                        self.input.push(' ');
                    }
                    self.input.push_str(t.trim());
                }
            }
            PlatformEvent::TrayShow => self.show_window(ctx),
            PlatformEvent::TraySettings => {
                self.open_settings();
                self.show_window(ctx);
            }
            PlatformEvent::TrayQuit => self.quit(ctx),
            PlatformEvent::Notice(msg) => {
                self.status = Some(msg);
            }
        }
    }

    /// Record one routing hop for the current user turn (short, log-safe).
    fn push_turn_hop(&mut self, hop: impl Into<String>) {
        if self.turn_hops.len() < 24 {
            self.turn_hops.push(hop.into());
        }
    }

    /// Mark the current turn's gate as skipped with an explicit reason.
    fn set_gate_skipped(&mut self, reason: &str) {
        let model = config::decision_label(&self.config.routing.decision);
        self.turn_gate = Some(trace::gate_skipped(reason, &model));
    }

    /// Build a fresh compact trace for a request about to be dispatched. Gate
    /// evaluation and prior hops for this user turn are copied in; all other
    /// fields are filled as events arrive.
    fn new_request_trace(&self, role: &str, label: &str, model: &str) -> RoutingTrace {
        let mut t = RoutingTrace::new(role, label, model);
        t.hops = self.turn_hops.clone();
        for h in &self.turn_hops {
            t.push_event(format!("hop: {h}"));
        }
        if let Some(g) = &self.turn_gate {
            t.record_gate(g.clone());
        }
        t
    }

    /// Attach response-model / timing facts to the message's trace and write
    /// the structured `routing trace:` log line (no prompts, no secrets).
    fn finalize_message_trace(
        &mut self,
        idx: Option<usize>,
        response_model: Option<String>,
        ttft_ms: Option<u64>,
        total_ms: Option<u64>,
    ) {
        let now_total = self.turn_clock.elapsed_ms();
        let Some(i) = idx else { return };
        let Some(m) = self.conv.messages.get_mut(i) else { return };
        let Some(t) = m.trace.as_mut() else { return };
        if let Some(rm) = response_model.filter(|s| !s.trim().is_empty()) {
            t.response_model = Some(rm.trim().to_string());
        }
        if let Some(v) = ttft_ms {
            t.ttft_ms = Some(v);
        }
        if let Some(v) = total_ms {
            t.total_ms = Some(v);
        } else if t.total_ms.is_none() {
            t.total_ms = now_total;
        }
        logging::info(&t.log_line());
    }

    /// Apply one text update to the streaming assistant message.
    ///
    /// There is exactly one authoritative message per generation (`stream_msg`),
    /// and its `content`/`reasoning` strings are the buffers: deltas are appended
    /// once, cumulative snapshots replace the buffer (see `crate::stream`).
    fn apply_stream_text(&mut self, content: Option<TextUpdate>, reasoning: Option<TextUpdate>) {
        if !self.first_token_logged && (content.is_some() || reasoning.is_some()) {
            self.first_token_logged = true;
            let ttft = self.turn_clock.elapsed_ms();
            if let Some(ms) = ttft {
                logging::info(&format!("enter->first token: {ms} ms"));
            }
            if let Some(i) = self.stream_msg {
                if let Some(t) = self.conv.messages.get_mut(i).and_then(|m| m.trace.as_mut()) {
                    if t.ttft_ms.is_none() {
                        t.ttft_ms = ttft;
                    }
                }
            }
        }
        if self.stream_msg.is_none() {
            let idx = self.conv.push(ChatMessage::assistant(""));
            self.stream_msg = Some(idx);
        }
        let Some(idx) = self.stream_msg else { return };
        let Some(m) = self.conv.messages.get_mut(idx) else { return };
        if let Some(update) = content {
            apply_text_update(&mut m.content, update);
        }
        if let Some(update) = reasoning {
            let r = m.reasoning.get_or_insert_with(String::new);
            apply_text_update(r, update);
        }
    }

    /// One text chunk arrived: count its characters and keep a slow repaint
    /// going so the header's live TPS marker keeps updating while streaming.
    fn note_stream_delta(&mut self, ctx: &egui::Context, chars: u64) {
        if self.stream_started.is_none() {
            self.stream_started = Some(Instant::now());
            if self.status.as_deref() == Some("Thinking…") {
                self.status = Some("Answering…".into());
            }
        }
        self.stream_chars = self.stream_chars.saturating_add(chars);
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }

    /// Tokens/second for the header marker: live estimate while streaming,
    /// backend-reported decode speed once a response has finished.
    fn tps_marker_text(&self) -> Option<String> {
        if self.busy {
            let t0 = self.stream_started?;
            let secs = t0.elapsed().as_secs_f64();
            if secs < 0.5 || self.stream_chars < 40 {
                return None;
            }
            let tps = (self.stream_chars as f64 / 4.0) / secs;
            return Some(format!("~{tps:.0} tok/s"));
        }
        self.last_tps.map(|t| format!("{t:.1} tok/s"))
    }

    fn handle_provider(&mut self, ev: ProviderEvent, ctx: &egui::Context) {
        match ev {
            ProviderEvent::ContentDelta(text) => {
                self.note_stream_delta(ctx, text.chars().count() as u64);
                self.apply_stream_text(Some(TextUpdate::Delta(text)), None);
            }
            ProviderEvent::ContentSnapshot(text) => {
                self.apply_stream_text(Some(TextUpdate::Snapshot(text)), None);
            }
            ProviderEvent::ReasoningDelta(text) => {
                self.note_stream_delta(ctx, text.chars().count() as u64);
                self.apply_stream_text(None, Some(TextUpdate::Delta(text)));
            }
            ProviderEvent::ReasoningSnapshot(text) => {
                self.apply_stream_text(None, Some(TextUpdate::Snapshot(text)));
            }
            ProviderEvent::Finished {
                finish_reason,
                mut tool_calls,
                prompt_tokens,
                completion_tokens,
                usage,
                response_model,
            } => {
                logging::info(&format!(
                    "request finish: finish_reason={} completion_tokens={} prompt_tokens={} max_tokens={} tool_calls={}",
                    finish_reason.as_deref().unwrap_or("-"),
                    completion_tokens.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    prompt_tokens.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    self.config.backends.primary.max_tokens,
                    tool_calls.len(),
                ));
                if let Some(u) = &usage {
                    // Backend speed metrics from the include_usage chunk, so the
                    // logs can be compared against direct FLM server speeds.
                    let est = self.request_estimate.clone();
                    let reported_prompt = u.prompt_tokens.or(prompt_tokens);
                    logging::info(&format!(
                        "response usage: {} finish_reason={} max_tokens={} body_bytes={} prompt_est={} prompt_tokens_reported={} delta={}",
                        u.log_line(),
                        finish_reason.as_deref().unwrap_or("-"),
                        self.config.backends.primary.max_tokens,
                        self.request_body_bytes,
                        est.as_ref().map(|e| e.total_est_tokens).unwrap_or(0),
                        reported_prompt.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                        match (est.as_ref().map(|e| e.total_est_tokens), reported_prompt) {
                            (Some(e), Some(p)) => (p as i64 - e as i64).to_string(),
                            _ => "-".into(),
                        },
                    ));
                    if let Some(e) = &est {
                        logging::info(&format!(
                            "response vs estimate: system={} tools={} history={} user={} assistant={} tool_msgs={} images={} image_dims={} live_time={} est_total={} flm_prompt_tokens={} flm_completion_tokens={} flm_cached_tokens={} flm_active_kv_tokens={}",
                            e.system_tokens, e.tools_tokens, e.history_tokens, e.user_tokens,
                            e.assistant_tokens, e.tool_tokens, e.images, e.images_desc.trim(),
                            e.live_time_tokens, e.total_est_tokens,
                            reported_prompt.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                            u.completion_tokens.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                            u.cached_tokens.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                            u.active_kv_tokens.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                        ));
                    }
                }
                let tps = usage
                    .as_ref()
                    .and_then(|u| {
                        u.decoding_speed_tps.or_else(|| match (u.completion_tokens, u.decoding_duration) {
                            (Some(c), Some(d)) if d > 0.0 => Some(c as f64 / d),
                            _ => None,
                        })
                    })
                    .or_else(|| {
                        let d = usage.as_ref().and_then(|u| u.decoding_duration)?;
                        let c = completion_tokens?;
                        (d > 0.0).then(|| c as f64 / d)
                    });
                if let Some(t) = tps {
                    self.last_tps = Some(t);
                }
                let idx = self.stream_msg.take();
                // The final synthesis request carries no tools; any stray call
                // the backend still emits is ignored so the turn can finish.
                if self.synthesis_turn {
                    tool_calls.clear();
                }
                // Some local models write a tool call as plain JSON text instead
                // of a structured tool_calls entry. Recover an exact, whole-message
                // JSON object whose keys/required fields match an advertised tool
                // and run it through the normal tool path.
                if tool_calls.is_empty() && self.config.tools.enabled && !self.synthesis_turn {
                    if let Some(idx) = idx {
                        let content = self
                            .conv
                            .messages
                            .get(idx)
                            .map(|m| m.content.clone())
                            .unwrap_or_default();
                        if !content.trim().is_empty() {
                            let tier_arg = match &self.route {
                                Route::Local(lr) => Some((
                                    lr.tier,
                                    !lr.suppress_escalate_tool
                                        && self.config.backends.escalation.enabled,
                                )),
                                Route::Escalated => None,
                            };
                            let specs: Vec<Value> = match tier_arg {
                                Some((tier, inc)) => self.tool_tiers().recovery_specs(tier, inc),
                                None => Vec::new(),
                            };
                            // Structured JSON recovery first; then the strict
                            // plain-text `name{...}` fallback when the user
                            // enabled it. Both only act on an exact advertised
                            // tool name at clean message boundaries.
                            let recovered = if let Some(call) =
                                crate::fastpath::recover_text_tool_call(&content, &specs)
                            {
                                Some(call)
                            } else if self.config.tools.plaintext_tool_fallback {
                                crate::fastpath::recover_plaintext_tool_call(&content, &specs)
                            } else {
                                None
                            };
                            if let Some(call) = recovered {
                                if let Some(m) = self.conv.messages.get_mut(idx) {
                                    m.content.clear();
                                    m.tool_calls.push(call.clone());
                                }
                                tool_calls = vec![call];
                            }
                        }
                    }
                }
                // Tier upgrade: the primary model asked for a wider tool set.
                // The call is consumed (never dispatched); the turn re-runs
                // with the pre-built wider blob, capped per user turn.
                if let Some((want, why)) = tool_tiers::intercept_request_more_tools(&mut tool_calls) {
                    let cur_tier = match &self.route {
                        Route::Local(lr) => Some(lr.tier),
                        Route::Escalated => None,
                    };
                    if let Some(cur) = cur_tier {
                        let max_up = self.config.routing.max_tier_upgrades_per_turn;
                        let tiers = self.tool_tiers();
                        if ToolTiers::is_upgrade(cur, want) && self.tier_upgrades_used < max_up {
                            if let Some(i) = idx {
                                if i + 1 == self.conv.messages.len() {
                                    self.conv.messages.pop();
                                } else if let Some(m) = self.conv.messages.get_mut(i) {
                                    m.content.clear();
                                    m.reasoning = None;
                                    m.tool_calls.clear();
                                    m.notice = None;
                                }
                            }
                            self.stream_msg = None;
                            self.stream_abort = None;
                            self.tool_turn = None;
                            self.tier_upgrades_used += 1;
                            logging::info(&format!(
                                "tier upgrade: from={} to={} used={} max={} reason={}",
                                cur.as_str(),
                                want.as_str(),
                                self.tier_upgrades_used,
                                max_up,
                                if why.is_empty() { "-" } else { why.as_str() }
                            ));
                            self.push_turn_hop(format!(
                                "primary({}) -> primary({}) (reason=request_more_tools:{})",
                                cur.as_str(),
                                want.as_str(),
                                if why.is_empty() { "-".to_string() } else { trace::safe_token(&why) }
                            ));
                            if let Route::Local(lr) = &mut self.route {
                                lr.tier = want;
                            }
                            self.start_request(ctx);
                            return;
                        }
                        logging::info(&format!(
                            "tier upgrade ignored: from={} to={} used={} max={}",
                            cur.as_str(),
                            want.as_str(),
                            self.tier_upgrades_used,
                            max_up
                        ));
                    }
                }
                // Escalation interception happens before normal tool dispatch:
                // no synthetic `tool` result goes back to the front-end model.
                let on_local_front_end = matches!(self.route, Route::Local(ref lr) if !lr.suppress_escalate_tool);
                match escalation::intercept_escalation_call(
                    &mut tool_calls,
                    on_local_front_end,
                    self.config.backends.escalation.enabled,
                    self.escalation_attempted,
                ) {
                    EscalationIntercept::Trigger(reason) => {
                        // Discard whatever partial answer/reasoning Bolt E4B
                        // streamed: the escalated model re-reads the raw turn.
                        if let Some(i) = idx {
                            if let Some(m) = self.conv.messages.get_mut(i) {
                                m.content.clear();
                                m.reasoning = None;
                                m.tool_calls.clear();
                                m.notice = None;
                                m.source = None;
                            }
                            if matches!(self.conv.messages.get(i), Some(m) if m.role == Role::Assistant && m.content.trim().is_empty() && m.tool_calls.is_empty()) {
                                self.conv.messages.pop();
                            }
                        }
                        self.stream_msg = None;
                        self.stream_abort = None;
                        self.tool_turn = None;
                        self.begin_escalation("auto", &reason);
                        self.start_request(ctx);
                        return;
                    }
                    EscalationIntercept::Ignored | EscalationIntercept::None => {}
                }
                self.finalize_message_trace(idx, response_model, None, None);
                if let Some(idx) = idx {
                    if let Some(m) = self.conv.messages.get_mut(idx) {
                        if !tool_calls.is_empty() {
                            m.tool_calls = tool_calls.clone();
                        }
                        if m.content.trim().is_empty() && tool_calls.is_empty() {
                            if let Some(r) = m.reasoning.clone() {
                                if m.reasoning.is_some() {
                                    // Keep reasoning visible if the model produced no answer.
                                    m.content = r;
                                    m.reasoning = None;
                                }
                            }
                        }
                    }
                }
                self.stream_abort = None;
                if let (Some(p), Some(c)) = (prompt_tokens, completion_tokens) {
                    let speed = tps.map(|t| format!(" · {t:.1} tok/s")).unwrap_or_default();
                    self.status = Some(format!(
                        "{} · prompt {p} tok · answer {c} tok{speed}",
                        finish_reason.clone().unwrap_or_else(|| "done".into())
                    ));
                } else {
                    self.status = finish_reason.clone();
                }
                if tool_calls.is_empty() || !self.config.tools.enabled || self.synthesis_turn {
                    self.finish_tool_turn_without_request();
                    self.finish_turn();
                } else {
                    // "Tool-call stream chunk finished": start the turnaround clock.
                    self.tool_turn = Some(ToolTurnTiming {
                        ready_at: Instant::now(),
                        parse_dispatch_ms: 0.0,
                        exec_ms: 0.0,
                        external_wait_ms: 0.0,
                        async_started: None,
                        tools: Vec::new(),
                    });
                    self.queued_tools.extend(tool_calls);
                    self.tool_round += 1;
                    self.process_tools(ctx);
                }
            }
            ProviderEvent::Error { message } => {
                self.stream_msg = None;
                self.stream_abort = None;
                self.busy = false;
                self.error = Some(message);
                self.note_activity();
                // Drop an empty placeholder so the transcript has no blank bubble.
                if let Some(last) = self.conv.messages.last() {
                    if last.role == Role::Assistant
                        && last.content.trim().is_empty()
                        && last.tool_calls.is_empty()
                    {
                        self.conv.messages.pop();
                    }
                }
            }
        }
    }

    fn handle_escalation(&mut self, ev: EscEvent, ctx: &egui::Context) {
        match ev {
            EscEvent::ContentDelta(t) => {
                self.escalation_partial = true;
                self.note_stream_delta(ctx, t.chars().count() as u64);
                self.apply_stream_text(Some(TextUpdate::Delta(t)), None);
            }
            EscEvent::ContentSnapshot(t) => {
                self.escalation_partial = true;
                self.apply_stream_text(Some(TextUpdate::Snapshot(t)), None);
            }
            EscEvent::ReasoningDelta(t) => {
                self.escalation_partial = true;
                self.note_stream_delta(ctx, t.chars().count() as u64);
                self.apply_stream_text(None, Some(TextUpdate::Delta(t)));
            }
            EscEvent::ReasoningSnapshot(t) => {
                self.escalation_partial = true;
                self.apply_stream_text(None, Some(TextUpdate::Snapshot(t)));
            }
            EscEvent::Finished {
                finish_reason,
                mut tool_calls,
                prompt_tokens,
                completion_tokens,
                cached_tokens,
                ttft_ms,
                total_ms,
                response_model,
            } => {
                let idx = self.stream_msg.take();
                // Final synthesis runs with tools omitted; never route stray
                // calls onward or hand the turn back.
                if self.synthesis_turn {
                    tool_calls.clear();
                }
                // Reversible routing: the escalated model can hand the turn back
                // to the primary backend. Clear sticky/pinned state and re-ask
                // the raw user turn on primary.
                if self.config.backends.escalation.supports_return_to_primary_tool {
                    if let escalation::ReturnIntercept::Return(reason) =
                        escalation::intercept_return_call(&mut tool_calls, true, true)
                    {
                        if let Some(i) = idx {
                            if i + 1 == self.conv.messages.len() {
                                self.conv.messages.pop();
                            } else if let Some(m) = self.conv.messages.get_mut(i) {
                                m.content.clear();
                                m.reasoning = None;
                                m.tool_calls.clear();
                                m.notice = None;
                                m.source = None;
                            }
                        }
                        self.stream_msg = None;
                        self.stream_abort = None;
                        self.tool_turn = None;
                        self.escalation_turn = None;
                        self.escalation_partial = false;
                        escalation::reset_session(&mut self.conv.escalation);
                        self.escalations_used = self.config.routing.max_escalations_per_turn.max(1);
                        self.escalation_attempted = true;
                        if let Some(b) = self.escalation_breaker() {
                            b.record_success(ttft_ms.unwrap_or(total_ms).min(u32::MAX as f64) as u32);
                        }
                        logging::info(&escalation::log_trigger("return_to_primary", &reason, false));
                        self.push_turn_hop(format!(
                            "escalation -> primary (reason=return_to_primary:{})",
                            trace::safe_token(&reason)
                        ));
                        self.route = Route::Local(LocalRoute::normal());
                        self.start_request(ctx);
                        return;
                    }
                }
                // The escalate tool never runs on an escalated or fallback
                // turn: drop any stray call without re-escalating.
                if !tool_calls.is_empty() {
                    let _ = escalation::intercept_escalation_call(
                        &mut tool_calls,
                        false,
                        self.config.backends.escalation.enabled,
                        true,
                    );
                }
                self.finalize_message_trace(
                    idx,
                    response_model,
                    ttft_ms.map(|v| v.max(0.0).round() as u64),
                    Some(total_ms.max(0.0).round() as u64),
                );
                let content = idx
                    .and_then(|i| self.conv.messages.get(i))
                    .map(|m| m.content.clone())
                    .unwrap_or_default();
                let notice = escalation::truncation_notice(finish_reason.as_deref(), &content);
                if let Some(i) = idx {
                    if let Some(m) = self.conv.messages.get_mut(i) {
                        if !tool_calls.is_empty() {
                            m.tool_calls = tool_calls.clone();
                        }
                        if let Some(n) = notice {
                            m.notice = Some(n.to_string());
                            m.retryable = true;
                        } else if finish_reason.as_deref() == Some("length") {
                            m.retryable = true;
                        }
                    }
                }
                self.stream_abort = None;
                let esc_label = config::escalation_label(&self.config.backends.escalation);
                logging::info(&escalation::log_finish(
                    finish_reason.as_deref().unwrap_or("stop"),
                    ttft_ms.unwrap_or(0.0),
                    total_ms,
                    prompt_tokens,
                    cached_tokens,
                    completion_tokens,
                    tool_calls.len(),
                    "none",
                    "none",
                    &esc_label,
                ));
                self.escalation_turn = None;
                self.escalation_partial = false;
                if let Some(b) = self.escalation_breaker() {
                    b.record_success(ttft_ms.unwrap_or(total_ms).min(u32::MAX as f64) as u32);
                }
                self.escalation_is_probe = false;
                if let (Some(p), Some(c)) = (prompt_tokens, completion_tokens) {
                    self.status = Some(format!(
                        "{} · prompt {p} tok · answer {c} tok",
                        finish_reason.clone().unwrap_or_else(|| "done".into())
                    ));
                } else {
                    self.status = finish_reason.clone();
                }
                if tool_calls.is_empty() || !self.config.tools.enabled || self.synthesis_turn {
                    self.finish_turn();
                } else {
                    self.tool_turn = Some(ToolTurnTiming {
                        ready_at: Instant::now(),
                        parse_dispatch_ms: 0.0,
                        exec_ms: 0.0,
                        external_wait_ms: 0.0,
                        async_started: None,
                        tools: Vec::new(),
                    });
                    self.queued_tools.extend(tool_calls);
                    self.tool_round += 1;
                    self.process_tools(ctx);
                }
            }
            EscEvent::Error { kind, message } => {
                self.stream_abort = None;
                self.handle_escalation_failure(kind, message, ctx);
            }
        }
    }

    /// Handle a failed escalated request: classify, log `escalation finish`,
    /// record the breaker failure, and resolve offline strictly to the primary
    /// backend (`stay_on_primary`) or an explicit notice + Retry (`error_only`).
    /// Mid-stream failures keep the partial text and never auto-restart.
    fn handle_escalation_failure(&mut self, kind: EscErrorKind, message: String, ctx: &egui::Context) {
        let cfg = self.config.backends.escalation.clone();
        let esc_label = config::escalation_label(&cfg);
        let primary_label = config::backend_label(&self.config.backends.primary);
        let had_partial = self.escalation_partial
            || self
                .stream_msg
                .and_then(|i| self.conv.messages.get(i))
                .map(|m| !m.content.trim().is_empty() || m.reasoning.is_some())
                .unwrap_or(false);
        let elapsed = self
            .escalation_turn
            .take()
            .map(|t| t.started.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        let kind_name = escalation::error_kind_label(kind);
        let fail_reason = kind_to_fail_reason(kind);
        if let Some(b) = self.escalation_breaker() {
            if let Some(fr) = fail_reason {
                b.record_failure(fr, self.escalation_is_probe);
            }
        }
        self.escalation_is_probe = false;
        let mode = self.config.routing.offline_fallback_mode;
        let decision = escalation::choose_fallback(mode, kind, self.fallback_attempted, had_partial);
        let fallback_token = if matches!(decision, FallbackChoice::Primary) { "primary" } else { "none" };
        logging::info(&escalation::log_finish(
            &kind_name,
            0.0,
            elapsed,
            None,
            None,
            None,
            0,
            fallback_token,
            &kind_name,
            fallback_token,
        ));
        logging::warn(&format!("escalation error: kind={kind_name} message={message}"));
        let notice = escalation::failure_notice(&esc_label, kind);
        self.status = Some(notice.clone());
        let idx = self.stream_msg.take();
        let placeholder_empty = idx
            .and_then(|i| self.conv.messages.get(i))
            .map(|m| m.content.trim().is_empty() && m.tool_calls.is_empty() && m.reasoning.is_none())
            .unwrap_or(true);
        match decision {
            FallbackChoice::Primary => {
                let failover_started = Instant::now();
                logging::info(&escalation::log_offline(
                    &kind_name,
                    false,
                    elapsed,
                    mode.as_str(),
                ));
                // Drop the empty placeholder; the primary backend re-asks the
                // raw turn with the full tier and no escalation tool.
                if idx.is_some() && placeholder_empty {
                    self.conv.messages.pop();
                }
                // A model that could not be reached does not pin the chat in
                // sticky mode.
                self.conv.escalation.sticky = false;
                self.fallback_attempted = true;
                self.escalation_partial = false;
                self.route = Route::Local(LocalRoute {
                    tag: Some(format!("{primary_label} offline")),
                    tier: ToolTier::Full,
                    suppress_escalate_tool: true,
                    notice: Some(escalation::offline_notice(&esc_label, &kind_name, &primary_label)),
                    fallback_reason: Some(kind_name.to_string()),
                    ..LocalRoute::normal()
                });
                self.push_turn_hop(format!(
                    "escalation -> primary (fallback reason={})",
                    trace::safe_token(&kind_name)
                ));
                self.start_request(ctx);
                let ms = failover_started.elapsed().as_secs_f64() * 1000.0;
                if ms > 50.0 {
                    logging::warn(&format!("offline failover dispatch took {ms:.0} ms"));
                }
            }
            FallbackChoice::None => {
                logging::info(&escalation::log_offline(
                    &kind_name,
                    false,
                    elapsed,
                    mode.as_str(),
                ));
                if let Some(i) = idx {
                    if let Some(m) = self.conv.messages.get_mut(i) {
                        if had_partial {
                            m.notice =
                                Some(escalation::stream_interrupted_notice(&esc_label, &kind_name));
                            m.retryable = true;
                        } else {
                            m.notice = Some(format!("{notice} — press Retry on {esc_label}"));
                            m.retryable = true;
                        }
                    }
                }
                self.busy = false;
                self.error = Some(message);
                self.note_activity();
                self.save_conversation();
            }
        }
    }

    /// `error_only` with the breaker open: no request was sent at all. Show the
    /// explicit notice on a retryable placeholder.
    fn fail_escalated_without_output(
        &mut self,
        cfg: &config::EscalationConfig,
        _primary_label: &str,
        reason: &str,
        ctx: &egui::Context,
    ) {
        let esc_label = config::escalation_label(cfg);
        let notice = escalation::failure_notice(&esc_label, EscErrorKind::Unreachable);
        let mut tr = self.new_request_trace("escalation", &esc_label, &cfg.model);
        tr.fallback_reason = Some(trace::safe_token(reason));
        tr.push_event(format!("not dispatched: {}", trace::safe_token(reason)));
        let idx = self.conv.push(ChatMessage::assistant(""));
        {
            let m = &mut self.conv.messages[idx];
            m.source = Some(esc_label.clone());
            m.notice = Some(format!("{notice} — press Retry on {esc_label}"));
            m.retryable = true;
            m.trace = Some(tr);
        }
        self.status = Some(notice);
        self.error = Some(format!("{esc_label} offline ({reason})"));
        self.busy = false;
        self.note_activity();
        self.save_conversation();
        ctx.request_repaint();
    }

    // ----------------------------------------------------------------- window

    /// Start a fresh conversation when the next chat happens after more than
    /// `ui.new_chat_after_minutes` of inactivity (0 disables it). Called when
    /// the window is shown and again just before a message is sent, so both
    /// "came back later" and "left the window open" begin a new chat. Returns
    /// true when a reset happened.
    fn maybe_new_chat_after_idle(&mut self, ctx: &egui::Context) -> bool {
        let limit = self.config.ui.new_chat_after_minutes;
        let idle = self.last_activity.elapsed();
        if !crate::chat::should_start_new_chat(
            idle.as_secs(),
            limit,
            !self.conv.messages.is_empty(),
            self.busy,
        ) {
            return false;
        }
        let mins = idle.as_secs() / 60;
        logging::info(&format!(
            "new chat after {:.1} min idle (limit {limit} min)",
            idle.as_secs_f64() / 60.0
        ));
        self.new_conversation(ctx);
        self.status = Some(format!("Started a new chat after {mins} min away."));
        true
    }

    /// Mark the current instant as chat activity, but only while the window is
    /// on screen: work that finishes in the background must not shorten an
    /// away gap the user is still in.
    fn note_activity(&mut self) {
        if self.visible {
            self.last_activity = Instant::now();
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.visible = true;
        // Check before any caller attaches a capture or selected text: a reset
        // here clears the old conversation's input and attachments, so the
        // hotkey paths below reorder their show before attaching.
        self.maybe_new_chat_after_idle(ctx);
        self.last_activity = Instant::now();
        self.focus_input = true;
        // A minimized window must be explicitly un-minimized; Visible(true) and
        // Focus alone leave it in the taskbar, so the hotkey looked dead while
        // the keystroke fell through to whatever app had focus.
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        // Windows can refuse SetForegroundWindow from a process that did not
        // receive the last input; the hotkey callback gives us the right, and
        // this Win32 raise (with AttachThreadInput fallback) forces the window
        // to the front. It is retried on the next frame, after eframe applies
        // the Visible(true) command.
        win::force_foreground_own_window();
        self.raise_pending = true;
        ctx.request_repaint();
    }

    /// Remember a foreign foreground window for "restore focus on dismiss"
    /// and as the screenshot target when Saccade itself has the foreground.
    fn remember_prev_window(&mut self, hwnd: isize) {
        if hwnd != 0 && !win::is_own_window(hwnd) {
            self.prev_window = Some(hwnd);
            self.capture_hint = Some(hwnd);
        }
    }

    /// Header action cluster: New, backend restart, history, settings, hide.
    /// Laid out from the right edge so it can sit beside either a full header
    /// row or the compact single-row header.
    fn header_actions(&mut self, ui: &mut egui::Ui, flm_clicked: &mut bool) {
        let ctx = ui.ctx().clone();
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if header_button(ui, HeaderIcon::Close, None, "Hide (Esc)") {
                self.dismiss(&ctx);
            }
            if header_button(ui, HeaderIcon::Settings, None, "Settings") {
                self.open_settings();
            }
            if header_button(ui, HeaderIcon::History, None, "History") {
                self.show_history = !self.show_history;
            }
            if header_button(
                ui,
                HeaderIcon::Restart,
                None,
                if self.backend_busy {
                    "FastFlowLM: working…"
                } else {
                    "Start / restart the FastFlowLM backend"
                },
            ) && !self.backend_busy
            {
                *flm_clicked = true;
            }
            if header_button(ui, HeaderIcon::Plus, Some("New"), "New conversation") {
                self.new_conversation(&ctx);
            }
        });
    }

    /// Window the user was actually looking at for a hotkey capture. When
    /// Saccade's own window held the foreground (it was left open), fall back
    /// to the last foreign window recorded when Saccade was shown.
    fn capture_target(&self, prev_hwnd: isize, prev_app: Option<&str>) -> Option<(isize, Option<String>)> {
        if prev_hwnd != 0 && !win::is_own_window(prev_hwnd) {
            return Some((prev_hwnd, prev_app.map(str::to_string)));
        }
        self.capture_hint
            .or(self.prev_window)
            .filter(|h| *h != 0 && !win::is_own_window(*h))
            .map(|h| (h, None))
    }

    /// Capture a foreign window while ensuring Saccade is not on screen: the
    /// capture is read from the screen, so an open Saccade window over the
    /// target's rectangle would end up in the shot instead of the content.
    fn grab_window(&mut self, hwnd: isize) -> Option<Capture> {
        // Hide unconditionally: the capture reads the screen, and a window that
        // was re-shown by Win32 without egui knowing (or was mid-hide) must not
        // end up in the shot. hide_own_window_now waits out the hide transition.
        self.visible = false;
        win::hide_own_window_now();
        win::capture_window(hwnd)
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        // The away clock starts when the visible window is dismissed; hiding
        // an already-hidden window (region hotkey start) must not erase it.
        if self.visible {
            self.last_activity = Instant::now();
        }
        self.visible = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    fn dismiss(&mut self, ctx: &egui::Context) {
        self.hide_window(ctx);
        if let Some(hwnd) = self.prev_window.take() {
            win::restore_foreground(hwnd);
        }
    }

    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        if let Some(h) = self.stream_abort.take() {
            h.abort();
        }
        win::request_platform_exit();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    // ----------------------------------------------------------------- attachments

    fn attach_capture(&mut self, image: &image::RgbaImage, label: &str) {
        if self.attachments.len() >= MAX_ATTACHMENTS {
            self.status = Some(format!("At most {MAX_ATTACHMENTS} images can be attached."));
            return;
        }
        let s = &self.config.screenshot;
        match attachments::encode_image(
            image,
            s.format,
            s.jpeg_quality,
            s.max_edge,
            s.max_pixels,
            Some(label.to_string()),
        ) {
            Ok(att) => {
                let shown_label = if label.is_empty() { "screen capture" } else { label };
                logging::info(&format!(
                    "attachment: {} raw {}×{} → sent {}×{} {} ~{} KB (max_edge {}, max_pixels {}, q{})",
                    shown_label,
                    image.width(),
                    image.height(),
                    att.width,
                    att.height,
                    att.mime,
                    attachment_kb(&att),
                    s.max_edge,
                    s.max_pixels,
                    s.jpeg_quality
                ));
                self.status = Some(format!(
                    "Attached {} ({}×{})",
                    shown_label,
                    att.width,
                    att.height
                ));
                self.attachments.push(att);
                self.focus_input = true;
            }
            Err(e) => self.error = Some(format!("Capture could not be encoded: {e}")),
        }
    }

    fn attach_window_capture(&mut self, cap: Option<Capture>, app: Option<&str>) {
        match cap {
            Some(cap) => {
                let label = if cap.label.is_empty() {
                    app.unwrap_or("screen capture").to_string()
                } else {
                    cap.label
                };
                self.attach_capture(&cap.image, &label);
            }
            None => {
                self.status = Some("The foreground window could not be captured.".into());
            }
        }
    }

    /// Capture button in the prompt window: hide Saccade while grabbing the
    /// remembered window behind it, then show and attach the result.
    fn prompt_screenshot(&mut self, ctx: &egui::Context) {
        self.note_activity();
        let target = self.capture_target(0, None);
        if let Some((hwnd, _)) = &target {
            self.prev_window = Some(*hwnd);
            self.capture_hint = Some(*hwnd);
        }
        let cap = match target {
            Some((hwnd, _)) => self.grab_window(hwnd),
            None => {
                // No remembered window: fall back to the monitor under the cursor.
                self.visible = false;
                win::hide_own_window_now();
                win::capture_monitor_at_cursor()
            }
        };
        self.show_window(ctx);
        self.attach_window_capture(cap, None);
    }

    fn attach_file_path(&mut self, path: &std::path::Path) {
        if self.attachments.len() >= MAX_ATTACHMENTS {
            self.status = Some(format!("At most {MAX_ATTACHMENTS} images can be attached."));
            return;
        }
        let s = &self.config.screenshot;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "image".into());
        match attachments::encode_file(path, s.format, s.jpeg_quality, s.max_edge, s.max_pixels, Some(name.clone())) {
            Ok(att) => {
                self.status = Some(format!("Attached {name} ({}×{})", att.width, att.height));
                self.attachments.push(att);
            }
            Err(e) => self.error = Some(e),
        }
    }

    // ----------------------------------------------------------------- chat flow

    fn tool_ctx(&self) -> ToolContext {
        ToolContext::new(config::notes_dir()).with_python(
            self.config.tools.python_path.clone(),
            self.config.tools.sympy_timeout_s,
        )
    }

    fn send(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let text = self.input.trim().to_string();
        let images = std::mem::take(&mut self.attachments);
        if text.is_empty() && images.is_empty() {
            return;
        }
        // The next chat after a long pause starts a new conversation, while
        // still sending what was just typed or attached.
        self.maybe_new_chat_after_idle(ctx);
        // A new user turn: reset per-turn guards and choose the route.
        self.escalation_attempted = false;
        self.fallback_attempted = false;
        self.escalation_partial = false;
        self.escalation_overrides = None;
        self.escalation_turn = None;
        self.escalation_is_probe = false;
        self.escalation_manual_probe = false;
        self.tier_upgrades_used = 0;
        self.escalations_used = 0;
        self.turn_gate = None;
        self.turn_hops.clear();
        self.route = Route::Local(LocalRoute::normal());
        self.last_activity = Instant::now();
        // Fresh stopwatch for this user turn (never accumulate from an earlier turn).
        self.turn_clock.restart();
        self.input.clear();
        self.focus_input = true;
        self.error = None;
        self.reset_tool_loop();
        self.queued_tools.clear();
        self.pending_confirm = None;
        self.awaiting_async_tool = None;
        self.pending_screen_capture = None;
        self.pending_type = None;
        self.conv.push_user(&text, images);
        self.busy = true;
        self.route_new_turn(ctx);
    }

    /// Pick the route for a freshly pushed user turn: sticky escalation, the
    /// decision gate (async), or plain primary with the full tool tier.
    fn route_new_turn(&mut self, ctx: &egui::Context) {
        let esc = self.config.backends.escalation.clone();
        let dec = self.config.routing.decision.clone();
        if !esc.enabled {
            self.set_gate_skipped("disabled");
            self.route = Route::Local(LocalRoute::normal());
            self.start_request(ctx);
            return;
        }
        if escalation::next_turn_route(&self.conv.escalation, &esc) == escalation::TurnRoute::Escalated {
            self.set_gate_skipped("sticky_escalation");
            self.begin_escalation("auto", "sticky");
            self.start_request(ctx);
            return;
        }
        let breaker_open = self.escalation_breaker().map(|b| b.is_open()).unwrap_or(false);
        if dec.enabled {
            if breaker_open {
                // Gate skipped: breaker is open, dispatch straight to primary.
                self.set_gate_skipped("breaker_open");
                logging::info(&format!(
                    "decision gate: model={} latency_ms=0 needs_escalation=- tool_tier=full full_prob=- initial_effort=none images=0 action=breaker_skip err=none",
                    config::decision_label(&dec)
                ));
                self.route = Route::Local(LocalRoute {
                    tier: ToolTier::Full,
                    suppress_escalate_tool: true,
                    ..LocalRoute::normal()
                });
                self.start_request(ctx);
            } else {
                self.start_decision_gate(ctx, dec, esc);
            }
            return;
        }
        // No gate: classic front end with the escalation escape hatch attached.
        self.set_gate_skipped("disabled");
        self.route = Route::Local(LocalRoute::normal());
        self.start_request(ctx);
    }

    /// Dispatch one request to the local FLM path or the escalated model.
    fn start_request(&mut self, ctx: &egui::Context) {
        match self.route {
            Route::Escalated => self.start_escalated_request(ctx),
            Route::Local(_) => self.start_local_request(ctx),
        }
    }

    /// Start an escalated request for the current conversation. Returns nothing;
    /// failures are handled by `handle_escalation` events or immediate fallback.
    fn start_escalated_request(&mut self, ctx: &egui::Context) {
        if self.tool_round > 0 {
            // A tool follow-up is its own request: measure its TTFT freshly.
            self.turn_clock.restart();
        }
        let cfg = self.config.backends.escalation.clone();
        let primary_label = config::backend_label(&self.config.backends.primary);
        if !cfg.enabled {
            self.route = Route::Local(LocalRoute::normal());
            self.start_local_request(ctx);
            return;
        }
        let esc_label = config::escalation_label(&cfg);
        let manual = self.escalation_manual_probe;
        self.escalation_manual_probe = false;
        let breaker = self.escalation_breaker();
        let client_pool = match breaker.as_ref().map(|b| b.acquire(manual)) {
            Some(DispatchPermit::FastFallback { reason }) => {
                // Circuit open: skip the remote client entirely. A manual Retry
                // always proceeds (acquire(true) never returns FastFallback).
                let reason_t = reason.log_token();
                logging::info(&escalation::log_offline(
                    &reason_t,
                    true,
                    0.0,
                    self.config.routing.offline_fallback_mode.as_str(),
                ));
                if self.config.routing.offline_fallback_mode == config::OfflineMode::StayOnPrimary {
                    self.conv.escalation.sticky = false;
                    self.fallback_attempted = true;
                    self.escalation_is_probe = false;
                    self.route = Route::Local(LocalRoute {
                        tag: Some(format!("{primary_label} offline")),
                        tier: ToolTier::Full,
                        suppress_escalate_tool: true,
                        notice: Some(escalation::offline_notice(&esc_label, &reason_t, &primary_label)),
                        fallback_reason: Some(reason_t.clone()),
                        ..LocalRoute::normal()
                    });
                    self.push_turn_hop(format!(
                        "escalation -> primary (fallback reason={})",
                        trace::safe_token(&reason_t)
                    ));
                    self.start_local_request(ctx);
                } else {
                    self.escalation_is_probe = false;
                    self.fail_escalated_without_output(
                        &cfg,
                        &primary_label,
                        "breaker_open",
                        ctx,
                    );
                }
                return;
            }
            Some(DispatchPermit::Proceed { is_probe, client }) => {
                self.escalation_is_probe = is_probe;
                Some(client)
            }
            None => {
                self.escalation_is_probe = false;
                None
            }
        };
        let api_key = escalation::resolve_api_key(&cfg);
        let client = Arc::new(match client_pool {
            Some(c) => EscalationClient::with_client(&cfg, api_key, c),
            None => match EscalationClient::new(&cfg, api_key) {
                Ok(c) => c,
                Err(e) => {
                    self.handle_escalation_failure(EscErrorKind::Unreachable, e, ctx);
                    return;
                }
            },
        });
        // Pin the session date and reasoning effort once (stable prefix cache).
        let today = escalation::today_date();
        let effort_override = self
            .escalation_overrides
            .as_ref()
            .and_then(|o| o.reasoning_effort.clone());
        let (current_date, effort) = escalation::pin_session(
            &mut self.conv.escalation,
            &cfg,
            &today,
            effort_override.as_deref(),
        );
        let max_tokens = self
            .escalation_overrides
            .as_ref()
            .and_then(|o| o.max_tokens)
            .unwrap_or(cfg.max_tokens);
        let tools_enabled = self.config.tools.enabled && !self.synthesis_turn;
        let all_specs: Option<Vec<Value>> = if tools_enabled {
            let mut specs = tools::specs_for(&self.config.tools);
            if self.config.research.mode != config::SearchMode::Offline {
                specs.extend(crate::research::specs());
            }
            Some(specs)
        } else {
            None
        };
        let mut system_prompt = crate::chat::build_system_prompt(
            &self.config.system_prompt,
            tools_enabled,
            if tools_enabled { self.config.research.mode } else { config::SearchMode::Offline },
        );
        if self.synthesis_turn {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(crate::chat::FINAL_SYNTHESIS_PROMPT);
        }
        let t_esc_build = Instant::now();
        let vision = VisionModel::for_model(&cfg.model, self.config.screenshot.image_max_tokens);
        let pl = escalation::build_payload(
            &cfg,
            &effort,
            max_tokens,
            current_date.as_deref(),
            &self.conv.messages,
            &system_prompt,
            all_specs.as_deref(),
            vision,
        );
        let host = escalation::host_of(&cfg.base_url);
        let images_sent = escalation::count_image_parts(&pl.payload);
        logging::info(&escalation::log_outbound(&cfg, &pl));
        logging::info(&escalation::log_target(
            &host,
            &cfg.model,
            &effort,
            max_tokens,
            pl.tools_sent,
            images_sent,
            pl.current_date.as_deref(),
        ));
        let esc_tool_names: Vec<String> = pl
            .payload
            .get("tools")
            .and_then(|v| v.as_array())
            .map(|a| trace::tool_names_from_specs(a))
            .unwrap_or_default();
        let mut tr = self.new_request_trace("escalation", &esc_label, &cfg.model);
        tr.effort = if effort.trim().is_empty() { None } else { Some(effort.clone()) };
        tr.record_tools(if tools_enabled { Some("full") } else { None }, &esc_tool_names);
        tr.push_event(trace::outbound_summary_json(
            pl.payload
                .get("messages")
                .and_then(|v| v.as_array())
                .map(|v| v.as_slice())
                .unwrap_or(&[]),
        ));
        // Reuse the placeholder when there is an empty one; otherwise add one.
        let reuse = matches!(
            self.stream_msg,
            Some(i) if matches!(self.conv.messages.get(i), Some(m) if m.role == Role::Assistant && m.content.is_empty() && m.tool_calls.is_empty() && m.reasoning.is_none())
        );
        let idx = if reuse {
            self.stream_msg.unwrap()
        } else {
            self.conv.push(ChatMessage::assistant(""))
        };
        {
            let m = &mut self.conv.messages[idx];
            m.content.clear();
            m.reasoning = None;
            m.tool_calls.clear();
            m.source = Some(esc_label.clone());
            m.retryable = false;
            m.trace = Some(tr.clone());
            m.notice = self.synthesis_notice.clone().or_else(|| if pl.images_stripped > 0 {
                Some(format!(
                    "Vision escalation is disabled: {} image(s) were not sent to {}.",
                    pl.images_stripped, esc_label
                ))
            } else {
                None
            });
        }
        self.stream_msg = Some(idx);
        // Harness overhead for an escalated turn: everything on the UI thread
        // between entering this function and handing the POST to the runtime.
        let esc_elapsed = t_esc_build.elapsed().as_nanos() as u64;
        let eff_param = cfg
            .reasoning_effort_param
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or("effort");
        let esc_timing = TurnTiming {
            other_ns: esc_elapsed,
            dns_cached: true,
            routed_model: cfg.model.clone(),
            think: if effort.trim().is_empty() {
                None
            } else {
                Some(format!("{eff_param}={}", effort.trim()))
            },
            ..Default::default()
        };
        esc_timing.emit(TurnPath::Escalation);
        self.stream_generation = self.stream_generation.wrapping_add(1);
        let generation = self.stream_generation;
        self.busy = true;
        self.first_token_logged = false;
        self.last_tps = None;
        self.stream_started = None;
        self.stream_chars = 0;
        self.escalation_partial = false;
        self.escalation_turn = Some(EscalationTurnInfo { started: Instant::now() });
        self.status = Some(format!("{esc_label} thinking…"));
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        let first = Duration::from_millis(cfg.first_token_timeout_ms.max(1));
        let total = Duration::from_millis(cfg.request_timeout_ms.max(1));
        let payload = pl.payload;
        let handle = self.rt.spawn(async move {
            client
                .stream_chat(&payload, first, total, |ev| {
                    let _ = tx.send(UiEvent::Escalation { generation, ev });
                    ctx2.request_repaint();
                })
                .await;
        });
        self.stream_abort = Some(handle.abort_handle());
    }

    /// Enter the escalated route for this turn and log the trigger.
    fn begin_escalation(&mut self, source: &str, reason: &str) {
        self.escalations_used = self.escalations_used.saturating_add(1);
        self.escalation_attempted =
            self.escalations_used >= self.config.routing.max_escalations_per_turn.max(1);
        self.route = Route::Escalated;
        if self.config.backends.escalation.sticky_after_escalation {
            self.conv.escalation.sticky = true;
        }
        logging::info(&escalation::log_trigger(
            source,
            reason,
            self.conv.escalation.sticky,
        ));
        self.push_turn_hop(format!(
            "primary -> escalation (reason={})",
            trace::safe_token(&format!("{source}:{reason}"))
        ));
    }

    fn start_local_request(&mut self, ctx: &egui::Context) {
        if self.tool_round > 0 {
            // A tool follow-up is its own request: measure its TTFT freshly.
            self.turn_clock.restart();
        }
        self.error = None;
        self.first_token_logged = false;
        let lr = match &self.route {
            Route::Local(l) => l.clone(),
            Route::Escalated => LocalRoute::normal(),
        };
        let provider = match self.provider() {
            Ok(p) => p,
            Err(e) => {
                self.busy = false;
                self.error = Some(e);
                self.template_cache = None;
                self.tool_turn = None;
                self.note_activity();
                return;
            }
        };
        let t_turn_start = Instant::now();
        let mut timing = TurnTiming::default();
        let t_schema = Instant::now();
        let b = self.config.backends.primary.clone();
        let mut model = lr.model_override.clone().unwrap_or_else(|| b.model.clone());
        if model.trim().is_empty() {
            // Empty configured model id: use the first model the endpoint
            // reports (no hardcoded identifier anywhere).
            model = self.models.first().cloned().unwrap_or_default();
        }
        let (think_param, think_on, think_off, reasoning) = b.thinking_request(lr.force_think);
        let max_tokens = lr.max_tokens_override.unwrap_or(b.max_tokens);
        let tools_enabled = self.config.tools.enabled && !self.synthesis_turn;
        // Pre-serialized tier blobs: O(1) Arc attach, byte-for-byte prefix cache.
        let tiers = self.tool_tiers();
        let include_escalate =
            !self.synthesis_turn && !lr.suppress_escalate_tool && self.config.backends.escalation.enabled;
        let tool_specs: Option<Arc<Vec<Value>>> = if tools_enabled {
            Some(tiers.specs_for_turn(lr.tier, include_escalate))
        } else {
            None
        };
        timing.schema_ns = t_schema.elapsed().as_nanos() as u64;
        let t_rebuild = Instant::now();
        // Backend-side tool-argument sanitizer: validate/normalize historical
        // `function.arguments` into JSON object strings before sending.
        if b.sanitize_tool_call_args {
            let t_san = Instant::now();
            let fixed = tool_tiers::sanitize_history(&mut self.conv.messages);
            timing.sanitize_ns = t_san.elapsed().as_nanos() as u64;
            if fixed > 0 {
                logging::info(&format!("tool-call arguments sanitized: repaired={fixed}"));
            }
        }
        // The research addendum tells the model the web tools are available.
        // Only include it when this turn's tier actually carries a research
        // spec; otherwise the model would be told to search without being
        // given web_search and may write a plaintext call instead.
        let research_prompt_mode = if tools_enabled
            && tool_specs
                .as_ref()
                .map(|specs| {
                    specs.iter().any(|s| {
                        s.get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|n| n.as_str())
                            .map(crate::research::is_research_tool)
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        {
            self.config.research.mode
        } else {
            config::SearchMode::Offline
        };
        let mut system_prompt = crate::chat::build_system_prompt(
            &self.config.system_prompt,
            tools_enabled,
            research_prompt_mode,
        );
        if self.synthesis_turn {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(crate::chat::FINAL_SYNTHESIS_PROMPT);
        }
        // Effective temperature follows the same thinking flag that selects
        // the serialized toggle (think=false pairs with `temperature`).
        let temperature = b.effective_temperature(reasoning);
        // Image geometry follows the served model: Qwen3.5's 32-px grid, or
        // Gemma 4's (Gemma4 / Nemotron Bolt E4B) 48-px grid and token budget.
        let vision = crate::chat::VisionModel::for_model(&model, self.config.screenshot.image_max_tokens);
        let image_max_tokens = match vision {
            crate::chat::VisionModel::Gemma4 { budget } if self.config.screenshot.image_max_tokens > 0 => budget,
            _ => 0,
        };
        let (trimmed, dropped) = crate::chat::trim_for_request(
            &self.conv.messages,
            b.context_tokens,
            max_tokens,
            &system_prompt,
            tool_specs.as_deref().map(|v| v.as_slice()),
            self.config.history.max_tokens,
            vision,
        );
        if dropped {
            logging::info(&format!(
                "context trim: sending {} of {} messages ({} tokens budget)",
                trimmed.len(),
                self.conv.messages.len(),
                b.context_tokens
            ));
        }
        // The image token budget is only sent when the request actually
        // carries an image; text-only turns omit it.
        let has_images = trimmed.iter().any(|m| !m.images.is_empty());
        let image_max_tokens = if has_images { image_max_tokens } else { 0 };
        let params = ChatParams {
            model: model.clone(),
            temperature,
            max_tokens,
            reasoning_param: think_param.clone(),
            reasoning_on_value: think_on.clone(),
            reasoning_off_value: think_off.clone(),
            reasoning,
            tools: tools_enabled,
            image_max_tokens,
        };
        // The static part of the request (system prompt, tool schemas, params)
        // is serialized into a reusable template; a follow-up request only
        // swaps in the conversation and the fresh live timestamp.
        let key = format!(
            "{}\u{1f}{}\u{1f}{:.4}\u{1f}{}\u{1f}{:?}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{:?}\u{1f}{}\u{1f}{}\u{1f}{}",
            system_prompt,
            model,
            temperature,
            max_tokens,
            lr.tier,
            think_param.trim(),
            think_on.trim(),
            think_off.trim(),
            reasoning,
            tools_enabled,
            self.config.research.mode,
            self.config.tools.python_path.trim(),
            image_max_tokens,
            include_escalate,
        );
        if !matches!(&self.template_cache, Some((k, _)) if *k == key) {
            self.template_cache = Some((
                key,
                RequestTemplate::new(&params, &system_prompt, tool_specs.as_deref().map(|v| v.as_slice())),
            ));
        }
        let template = &self.template_cache.as_ref().expect("template cache").1;
        // Serialize the request here on the UI thread: the static prefix is
        // reused byte-for-byte and the live local date/time (computed fresh for
        // every path: chat, screenshot, tool follow-up, retry) is appended
        // after it, so FLM's prefix cache stays valid.
        let live_time = crate::chat::local_time_line();
        let est = crate::chat::estimate_sections(&system_prompt, tool_specs.as_deref().map(|v| v.as_slice()), &trimmed, &live_time, vision);
        logging::info(&format!("request sections: {}", est.log_line()));
        if let Some(specs) = tool_specs.as_deref() {
            let parts: Vec<String> = crate::chat::tool_breakdown(specs.as_slice())
                .into_iter()
                .map(|(n, c, t)| format!("{n}={c}ch/{t}tok"))
                .collect();
            logging::info(&format!("request tools: {}", parts.join(", ")));
        }
        // Log the actual outbound fields from the serialized template, not a
        // reconstruction from settings, so an omitted toggle is visible.
        let think_param_s = think_param.trim();
        let think_val = if reasoning { think_on.trim() } else { think_off.trim() };
        let think_sent = !think_param_s.is_empty() && template.has_reasoning_field(think_param_s);
        logging::info(&format!(
            "request sampling: fields=[{}] tools={} think_field={} configured_toggle={} reasoning_on={} response_format=absent top_p=absent top_k=absent min_p=absent penalties=absent history_cap={} context_tokens={} screenshot_max_edge={} screenshot_max_pixels={} vision={} image_max_tokens={}",
            template.body_fields_summary(),
            tool_specs.as_ref().map(|t| t.len()).unwrap_or(0),
            if think_sent {
                format!("{think_param_s}={think_val}")
            } else if think_param_s.is_empty() {
                "none".to_string()
            } else {
                format!("absent({think_param_s} had no {} value)", if reasoning { "on" } else { "off" })
            },
            if think_param_s.is_empty() {
                "none".to_string()
            } else {
                format!("{}/on={}/off={}", think_param_s, think_on.trim(), think_off.trim())
            },
            reasoning,
            self.config.history.max_tokens, b.context_tokens, self.config.screenshot.max_edge, self.config.screenshot.max_pixels,
            match vision {
                crate::chat::VisionModel::Qwen35 => "qwen35".to_string(),
                crate::chat::VisionModel::Gemma4 { budget } => format!("gemma4(budget={budget})"),
            },
            if image_max_tokens > 0 { image_max_tokens.to_string() } else { "absent".to_string() },
        ));
        let body = match template.build_bytes(&trimmed, &live_time) {
            Ok(b) => b,
            Err(e) => {
                self.busy = false;
                self.error = Some(format!("could not serialize request: {e}"));
                self.tool_turn = None;
                self.note_activity();
                return;
            }
        };
        let rebuild_serialize_ms = t_rebuild.elapsed().as_secs_f64() * 1000.0;
        timing.serialize_ns = t_rebuild.elapsed().as_nanos() as u64;
        let elapsed = t_turn_start.elapsed().as_nanos() as u64;
        timing.other_ns = elapsed
            .saturating_sub(timing.schema_ns)
            .saturating_sub(timing.serialize_ns)
            .saturating_sub(timing.state_ns)
            .saturating_sub(timing.sanitize_ns);
        timing.dns_cached = true;
        timing.routed_model = model.clone();
        timing.think = if think_sent {
            Some(format!("{think_param_s}={think_val}"))
        } else {
            None
        };
        let turn_path = if lr.suppress_escalate_tool && lr.notice.is_some() {
            TurnPath::FastFallback
        } else {
            TurnPath::Primary
        };
        timing.emit(turn_path);
        self.request_estimate = Some(est);
        self.request_body_bytes = body.len();

        // Placeholder for the streaming answer (added after the payload is built so
        // the empty message is never sent to the backend).
        let primary_label = config::backend_label(&self.config.backends.primary);
        let local_tool_names: Vec<String> = tool_specs
            .as_deref()
            .map(|specs| trace::tool_names_from_specs(specs.as_slice()))
            .unwrap_or_default();
        let mut tr = self.new_request_trace("primary", &primary_label, &model);
        tr.think = if think_sent {
            Some(format!("{think_param_s}={think_val}"))
        } else {
            None
        };
        tr.fallback_reason = lr.fallback_reason.clone();
        tr.record_tools(
            if tools_enabled { Some(lr.tier.as_str()) } else { None },
            &local_tool_names,
        );
        tr.push_event(trace::outbound_summary_with_system(&system_prompt, &trimmed));
        let idx = self.conv.push(ChatMessage::assistant(""));
        {
            let m = &mut self.conv.messages[idx];
            m.source = lr.tag.clone();
            m.notice = self.synthesis_notice.clone().or_else(|| lr.notice.clone());
            m.trace = Some(tr);
        }
        self.stream_msg = Some(idx);
        self.stream_generation = self.stream_generation.wrapping_add(1);
        let generation = self.stream_generation;
        self.busy = true;
        self.last_tps = None;
        self.stream_started = None;
        self.stream_chars = 0;
        self.status = Some("Thinking…".into());

        // Turnaround instrumentation ends the moment the POST body is handed to
        // the HTTP stack (never at FLM prefill/decode completion).
        let pending = self.tool_turn.take().map(|t| {
            let tool = if t.tools.is_empty() {
                "tool".to_string()
            } else {
                t.tools.join("+")
            };
            (tool, t)
        });
        let send_instant: Arc<OnceLock<Instant>> = Arc::new(OnceLock::new());
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        let provider2 = provider.clone();
        let handle = self.rt.spawn(async move {
            let sent = send_instant.clone();
            let post = provider2.post_chat_bytes_timed(body, sent.clone()).await;
            if let Some((tool, tt)) = pending {
                let sent_at = sent.get().copied().unwrap_or_else(Instant::now);
                let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
                let total = ms(sent_at.saturating_duration_since(tt.ready_at));
                let http_send = (total
                    - tt.parse_dispatch_ms
                    - tt.exec_ms
                    - tt.external_wait_ms
                    - rebuild_serialize_ms)
                    .max(0.0);
                let timings = ToolTimings {
                    parse_dispatch_ms: tt.parse_dispatch_ms,
                    exec_ms: tt.exec_ms,
                    external_wait_ms: tt.external_wait_ms,
                    rebuild_serialize_ms,
                    http_send_ms: http_send,
                    total_turnaround_ms: total,
                    harness_ms: (total - tt.external_wait_ms).max(0.0),
                };
                // Outside the measured budget: log after the POST is on its way.
                timings.log(&tool);
            }
            match post {
                Ok(resp) => {
                    provider2
                        .consume_stream(resp, |ev| {
                            let _ = tx.send(UiEvent::Provider { generation, ev });
                            // Repaint requests are coalesced by egui into at most one
                            // frame, so rapid tokens never cause per-token rendering.
                            ctx2.request_repaint();
                        })
                        .await;
                }
                Err(message) => {
                    let _ = tx.send(UiEvent::Provider {
                        generation,
                        ev: ProviderEvent::Error { message },
                    });
                    ctx2.request_repaint();
                }
            }
        });
        self.stream_abort = Some(handle.abort_handle());
        if let Some(ms) = self.turn_clock.elapsed_ms() {
            logging::info(&format!("enter->request spawned: {ms} ms"));
        }
    }

    /// A finished turn with no tool calls to follow up: drop any stale timing.
    fn finish_tool_turn_without_request(&mut self) {
        self.tool_turn = None;
    }

    fn cancel_stream(&mut self, ctx: &egui::Context) {
        if let Some(h) = self.stream_abort.take() {
            h.abort();
        }
        // Invalidate any event already in flight from the cancelled generation.
        self.stream_generation = self.stream_generation.wrapping_add(1);
        if self.stream_msg.take().is_some() {
            if let Some(last) = self.conv.messages.last_mut() {
                let empty = last.role == Role::Assistant
                    && last.content.trim().is_empty()
                    && last.tool_calls.is_empty()
                    && last.reasoning.is_none();
                if empty {
                    self.conv.messages.pop();
                } else if matches!(self.route, Route::Escalated) {
                    // Keep partial escalated output, clearly marked canceled.
                    last.notice = Some("Canceled — partial response kept".into());
                }
            }
        }
        self.escalation_turn = None;
        self.escalation_partial = false;
        self.synthesis_turn = false;
        self.synthesis_notice = None;
        self.active_tool = None;
        self.pending_loop_stop = None;
        self.busy = false;
        self.status = Some("Stopped.".into());
        self.save_conversation();
        self.note_activity();
        ctx.request_repaint();
    }

    fn finish_turn(&mut self) {
        self.busy = false;
        self.stream_abort = None;
        self.escalation_turn = None;
        self.synthesis_turn = false;
        self.synthesis_notice = None;
        self.active_tool = None;
        self.pending_loop_stop = None;
        // Sticky chats keep routing to the escalated model; everything else
        // returns to the normal local model for the next turn.
        let sticky = self.config.backends.escalation.enabled
            && self.config.backends.escalation.sticky_after_escalation
            && self.conv.escalation.sticky;
        if !sticky {
            self.route = Route::Local(LocalRoute::normal());
        }
        self.save_conversation();
        self.note_activity();
    }

    /// Leave the escalation backend for this chat: drop sticky routing plus the pinned date
    /// and reasoning effort, and route the next request to local FLM.
    fn back_to_local(&mut self, ctx: &egui::Context) {
        if self.busy && matches!(self.route, Route::Escalated) {
            self.cancel_stream(ctx);
        }
        escalation::reset_session(&mut self.conv.escalation);
        self.route = Route::Local(LocalRoute::normal());
        self.escalation_attempted = false;
        self.fallback_attempted = false;
        self.escalation_overrides = None;
        let primary_label = config::backend_label(&self.config.backends.primary);
        self.status = Some(format!("Back to {primary_label}."));
        self.save_conversation();
        ctx.request_repaint();
    }

    /// Manual override: re-ask the last turn on the primary backend with the
    /// full tool tier (and the escalation escape hatch still attached).
    fn retry_with_full_tools(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        self.turn_clock.restart();
        self.reset_tool_loop();
        self.set_gate_skipped("manual_retry");
        self.push_turn_hop("primary -> primary(full) (reason=manual_retry)");
        self.route = Route::Local(LocalRoute {
            tier: ToolTier::Full,
            ..LocalRoute::normal()
        });
        self.tier_upgrades_used = 0;
        self.error = None;
        self.busy = true;
        self.start_request(ctx);
    }

    /// Retry the last turn on the primary backend only: keeps the partial
    /// escalated text, clears sticky routing, and re-asks with the primary's
    /// full tool tier (no escalation escape hatch on this run).
    fn retry_on_primary(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        self.turn_clock.restart();
        self.reset_tool_loop();
        escalation::reset_session(&mut self.conv.escalation);
        self.set_gate_skipped("manual_retry");
        self.push_turn_hop("escalation -> primary (reason=manual_retry)");
        self.escalation_attempted = true;
        self.fallback_attempted = true;
        self.route = Route::Local(LocalRoute {
            tier: ToolTier::Full,
            suppress_escalate_tool: true,
            ..LocalRoute::normal()
        });
        self.error = None;
        self.busy = true;
        self.start_request(ctx);
    }

    /// Manual escalation of the last user turn (Retry on the escalation backend, truncation
    /// retries). Drops that turn's previous answer/tool messages and asks the
    /// escalated model again with optional overrides.
    fn retry_turn_on_escalation(
        &mut self,
        overrides: Option<EscalationOverrides>,
        source: &str,
        reason: &str,
        ctx: &egui::Context,
    ) {
        if self.busy || !self.config.backends.escalation.enabled {
            return;
        }
        let Some(last_user) = self.conv.messages.iter().rposition(|m| m.role == Role::User) else {
            return;
        };
        if self.conv.messages.len() > last_user + 1 {
            self.conv.messages.truncate(last_user + 1);
        }
        self.stream_msg = None;
        self.stream_abort = None;
        self.tool_turn = None;
        self.reset_tool_loop();
        self.queued_tools.clear();
        self.pending_confirm = None;
        self.awaiting_async_tool = None;
        self.error = None;
        self.escalation_partial = false;
        self.fallback_attempted = false;
        self.escalation_overrides = overrides;
        self.escalation_manual_probe = true;
        self.escalations_used = 0;
        self.turn_clock.restart();
        self.set_gate_skipped("manual_retry");
        self.busy = true;
        self.begin_escalation(source, reason);
        self.start_request(ctx);
    }

    fn save_conversation(&mut self) {
        if !self.config.history.enabled || self.config.history.ephemeral {
            return;
        }
        if self.conv.messages.is_empty() {
            return;
        }
        if let Err(e) = self.store.save(&self.conv) {
            logging::warn(&format!("save conversation: {e}"));
            self.status = Some(format!("History could not be saved: {e}"));
        }
    }

    // ----------------------------------------------------------------- tools

    /// Start a fresh tool loop for a new user turn or manual retry.
    fn reset_tool_loop(&mut self) {
        self.tool_round = 0;
        self.synthesis_turn = false;
        self.synthesis_notice = None;
        self.active_tool = None;
        self.pending_loop_stop = None;
        self.tool_failure_guard =
            RepeatFailureGuard::new(self.config.tools.max_repeat_tool_failures);
    }

    /// Finish the turn with one request that carries no tools: the instruction
    /// asks the model to answer from the tool results already collected and to
    /// flag anything unverified. The notice is shown on its own line under the
    /// answer, never glued to the assistant text.
    fn begin_final_synthesis(&mut self, ctx: &egui::Context, notice: String, log_reason: &str) {
        if self.synthesis_turn {
            return;
        }
        self.synthesis_turn = true;
        self.synthesis_notice = Some(notice.clone());
        self.status = Some(notice);
        self.queued_tools.clear();
        crate::chat::strip_trailing_placeholders(&mut self.conv.messages);
        logging::info(&format!(
            "tool loop: final synthesis without tools reason={log_reason}"
        ));
        self.turn_clock.restart();
        self.error = None;
        self.tool_turn = None;
        self.start_request(ctx);
    }


    fn process_tools(&mut self, ctx: &egui::Context) {
        if self.tool_dispatch_active {
            // A synchronous tool finished inline and called back into
            // dispatch; the outer loop continues from here (one follow-up
            // request, no duplicate dispatches).
            return;
        }
        self.tool_dispatch_active = true;
        loop {
            if self.awaiting_async_tool.is_some() || self.pending_confirm.is_some() {
                self.tool_dispatch_active = false;
                return;
            }
            let Some(call) = self.queued_tools.pop_front() else {
                self.tool_dispatch_active = false;
                if let Some((notice, reason)) = self.pending_loop_stop.take() {
                    self.begin_final_synthesis(ctx, notice, &reason);
                    return;
                }
                let max_rounds = self.config.tools.max_tool_rounds;
                match tool_loop::after_tool_queue_empty(
                    self.tool_round,
                    max_rounds,
                    self.synthesis_turn,
                ) {
                    ToolLoopStep::ContinueWithTools => self.start_request(ctx),
                    ToolLoopStep::FinalSynthesis => {
                        let notice = crate::chat::tool_round_limit_notice(max_rounds);
                        let reason = format!("tool_round_limit rounds={max_rounds}");
                        self.begin_final_synthesis(ctx, notice, &reason);
                    }
                    ToolLoopStep::Finish => {
                        self.finish_tool_turn_without_request();
                        self.finish_turn();
                    }
                }
                return;
            };
            if tools::requires_confirmation(&call.function.name) {
                self.pending_confirm = Some(call);
                self.tool_dispatch_active = false;
                return;
            }
            self.run_tool(call, ctx);
        }
    }

    fn run_tool(&mut self, call: ToolCall, ctx: &egui::Context) {
        let name = call.function.name.clone();
        let args = call.function.arguments.clone();
        self.active_tool = Some((name.clone(), args.clone()));
        // parse/validate step of the turnaround measurement (argument JSON).
        if let Some(tt) = self.tool_turn.as_mut() {
            let t_parse = Instant::now();
            if !args.trim().is_empty() {
                let _ = serde_json::from_str::<Value>(&args);
            }
            tt.parse_dispatch_ms += t_parse.elapsed().as_secs_f64() * 1000.0;
            tt.tools.push(name.clone());
        }
        if crate::research::is_research_tool(&name) {
            self.spawn_research_tool(call, ctx);
            return;
        }
        if name == "capture_screen" {
            self.start_screen_capture(call, ctx);
            return;
        }
        if name == "type_text" {
            self.start_type_text(call, ctx);
            return;
        }
        let t_exec = Instant::now();
        let result = tools::execute(&self.tool_ctx(), &name, &args);
        let exec_ms = t_exec.elapsed().as_secs_f64() * 1000.0;
        if let Some(tt) = self.tool_turn.as_mut() {
            tt.exec_ms += exec_ms;
        }
        if matches!(name.as_str(), "open_url" | "open_app" | "open_path") {
            // A new window was opened by Saccade: the window that had focus
            // when Saccade appeared is no longer what the user is looking at,
            // so a following capture_screen checks the screen instead.
            self.capture_hint = None;
        }
        self.finish_tool(call.id, result, ctx);
    }

    fn spawn_research_tool(&mut self, call: ToolCall, ctx: &egui::Context) {
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        let id = call.id.clone();
        let name = call.function.name.clone();
        let args = call.function.arguments.clone();
        let cfg = self.config.clone();
        self.awaiting_async_tool = Some(call);
        self.status = Some(format!("Running {name}…"));
        // Clear external-wait accounting so the next tool turn measures only
        // this request's network time.
        let _ = crate::research::net::take_external_wait_us();
        if let Some(tt) = self.tool_turn.as_mut() {
            tt.async_started = Some(Instant::now());
        }
        self.rt.spawn(async move {
            let result = crate::research::execute(cfg, &name, &args).await;
            let _ = tx.send(UiEvent::ToolDone { id, result });
            ctx2.request_repaint();
        });
    }

    /// Model asked for a screen capture (the user already approved it). Hide the
    /// window now; the capture itself runs at the start of the next frame, once
    /// the window really is off the screen, so the shot shows what the user sees.
    fn start_screen_capture(&mut self, call: ToolCall, ctx: &egui::Context) {
        self.pending_screen_capture = Some(call.id);
        self.status = Some("Capturing the screen…".into());
        self.hide_window(ctx);
        ctx.request_repaint();
    }

    fn run_screen_capture(&mut self, id: String, ctx: &egui::Context) {
        // Hide synchronously at the Win32 level and flush the compositor: the
        // queued egui Visible(false) was not applied before the capture, so the
        // screenshot used to include Saccade's own window.
        win::hide_own_window_now();
        // Prefer the window the user was looking at when Saccade opened: its
        // own pixels are much sharper inside the same image budget than a
        // whole-monitor grab, and it picks the right display on multi-monitor
        // setups. Fall back to the monitor under the cursor.
        let from_window = self
            .capture_hint
            .filter(|h| *h != 0 && !win::is_own_window(*h))
            .and_then(win::capture_window);
        let cap = from_window.or_else(win::capture_monitor_at_cursor);
        self.show_window(ctx);
        let result = match cap {
            Some(cap) => {
                let s = &self.config.screenshot;
                match attachments::encode_image(
                    &cap.image,
                    s.format,
                    s.jpeg_quality,
                    s.max_edge,
                    s.max_pixels,
                    Some(cap.label.clone()),
                ) {
                    Ok(att) => {
                        logging::info(&format!(
                            "screen capture tool: {} raw {}×{} → sent {}×{} {} ~{} KB (max_edge {}, max_pixels {}, q{})",
                            cap.label,
                            cap.image.width(),
                            cap.image.height(),
                            att.width,
                            att.height,
                            att.mime,
                            attachment_kb(&att),
                            s.max_edge,
                            s.max_pixels,
                            s.jpeg_quality
                        ));
                        let text = format!(
                            "Screen captured ({}): {}×{} px. The image is attached in the next message.",
                            cap.label, att.width, att.height
                        );
                        self.finish_tool_with_images(id, Ok(text), vec![att], ctx);
                        return;
                    }
                    Err(e) => Err(format!("screen capture could not be encoded: {e}")),
                }
            }
            None => Err("the screen could not be captured".into()),
        };
        self.finish_tool(id, result, ctx);
    }

    /// Model asked to type into the user's selected text box (already approved).
    /// Queue it for the next frame so the Win32 foreground switch happens
    /// before the window is hidden and before any keys are sent.
    fn start_type_text(&mut self, call: ToolCall, ctx: &egui::Context) {
        match tools::parse_type_text(&call.function.arguments) {
            Ok(args) => {
                self.pending_type = Some(PendingType { id: call.id, args });
                self.status = Some("Typing into the selected text box…".into());
                ctx.request_repaint();
            }
            Err(e) => self.finish_tool(call.id, Err(e), ctx),
        }
    }

    fn run_type_text(&mut self, pending: PendingType, ctx: &egui::Context) {
        let target = self
            .capture_hint
            .or(self.prev_window)
            .filter(|h| *h != 0 && !win::is_own_window(*h))
            .unwrap_or(0);
        let result = win::type_text_into_foreign_window(
            target,
            &pending.args.text,
            pending.args.replace,
            pending.args.submit,
        );
        match &result {
            Ok(text) => logging::info(&format!("type_text tool: {text}")),
            Err(e) => logging::info(&format!("type_text tool failed: {e}")),
        }
        // Bring the conversation window back; the keystrokes are already in.
        self.show_window(ctx);
        self.status = None;
        self.finish_tool(pending.id, result, ctx);
    }

    fn finish_tool(
        &mut self,
        id: String,
        result: Result<String, String>,
        ctx: &egui::Context,
    ) {
        self.finish_tool_with_images(id, result, Vec::new(), ctx);
    }

    fn finish_tool_with_images(
        &mut self,
        id: String,
        result: Result<String, String>,
        images: Vec<ImageAttachment>,
        ctx: &egui::Context,
    ) {
        let failed = result.is_err();
        let content = match result {
            Ok(text) => text,
            Err(e) => format!("Tool error: {e}"),
        };
        let active = self.active_tool.take();
        crate::citations::collect_sources(&content, &mut self.sources);
        let msg = if images.is_empty() {
            ChatMessage::tool(id, content.clone())
        } else {
            ChatMessage::tool(id, content.clone()).with_images(images)
        };
        self.conv.push(msg);
        if failed {
            if let Some((name, args)) = active {
                let signature = FailureSignature::new(&name, &args, &content);
                if let Some(stop) = self.tool_failure_guard.record(signature) {
                    let notice = crate::chat::repeated_tool_failure_notice(
                        &stop.signature.tool,
                        stop.repeats,
                    );
                    let reason = format!(
                        "repeated_tool_failure tool={} repeats={}",
                        stop.signature.tool, stop.repeats
                    );
                    // Every remaining call of this round still needs a tool
                    // result so no assistant tool_call is left unanswered.
                    let skip = format!(
                        "Tool skipped: repeated identical failures of `{}` stopped the tool loop.",
                        stop.signature.tool
                    );
                    let queued: Vec<ToolCall> = self.queued_tools.drain(..).collect();
                    for call in queued {
                        self.conv.push(ChatMessage::tool(call.id, skip.clone()));
                    }
                    self.pending_loop_stop = Some((notice, reason));
                }
            }
        }
        self.process_tools(ctx);
    }

    fn approve_tool(&mut self, ctx: &egui::Context) {
        if let Some(call) = self.pending_confirm.take() {
            self.run_tool(call, ctx);
        }
    }

    fn deny_tool(&mut self, ctx: &egui::Context) {
        if let Some(call) = self.pending_confirm.take() {
            self.active_tool = Some((call.function.name.clone(), call.function.arguments.clone()));
            self.finish_tool(
                call.id.clone(),
                Err("Denied by the user. Do not retry this call.".into()),
                ctx,
            );
        }
    }

    // ----------------------------------------------------------------- settings

    fn open_settings(&mut self) {
        self.settings_draft = Some(self.config.clone());
        self.api_key_draft = secrets::get(API_KEY_SECRET).unwrap_or_default();
        self.escalation_api_key_draft =
            secrets::get(ESCALATION_API_KEY_SECRET).unwrap_or_default();
        self.endpoint_tests = EndpointTestStates::default();
        self.show_settings = true;
    }

    /// Run a Settings "Test endpoint" probe with the unsaved draft values in the
    /// background; the result arrives as `UiEvent::EndpointTest`.
    fn start_endpoint_test(&mut self, role: EndpointRole, ctx: &egui::Context) {
        let Some(draft) = self.settings_draft.clone() else {
            return;
        };
        let nonempty = |s: &str| {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t.to_string()) }
        };
        let mut pcfg = draft.backends.primary.clone();
        pcfg.api_key = nonempty(&self.api_key_draft);
        let mut ecfg = draft.backends.escalation.clone();
        ecfg.api_key = nonempty(&self.escalation_api_key_draft);
        let dcfg = draft.routing.decision.clone();
        self.endpoint_tests.set(role, Some(EndpointTestState::Running));
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        self.rt.spawn(async move {
            let report = match role {
                EndpointRole::Primary => endpoint_test::test_primary(&pcfg).await,
                EndpointRole::Escalation => endpoint_test::test_escalation(&ecfg).await,
                EndpointRole::Decision => endpoint_test::test_decision(&dcfg).await,
            };
            let _ = tx.send(UiEvent::EndpointTest { role, report });
            ctx2.request_repaint();
        });
    }

    fn apply_settings(&mut self, ctx: &egui::Context) {
        let Some(draft) = self.settings_draft.take() else {
            return;
        };
        let mut errs = draft.validate();
        if draft.backends.primary.auto_start {
            if let Err(e) = flm::build_launch(&draft.backends.primary) {
                errs.push(format!("FastFlowLM command: {e}"));
            }
        }
        if !errs.is_empty() {
            self.error = Some(errs.join("; "));
            self.settings_draft = Some(draft);
            return;
        }
        // API keys: in DPAPI-protected secrets.dat, never in config.toml. Both
        // roles follow the same precedence: a named env var wins, else the
        // stored secret is used.
        let key = self.api_key_draft.trim().to_string();
        let esc_key = self.escalation_api_key_draft.trim().to_string();
        let secret_result = secrets::set(
            API_KEY_SECRET,
            if key.is_empty() { None } else { Some(key.as_str()) },
        )
        .and_then(|()| {
            secrets::set(
                ESCALATION_API_KEY_SECRET,
                if esc_key.is_empty() { None } else { Some(esc_key.as_str()) },
            )
        });
        let mut new_cfg = draft.clone();
        new_cfg.backends.primary.api_key = if key.is_empty() { None } else { Some(key) };
        new_cfg.backends.escalation.api_key = if esc_key.is_empty() { None } else { Some(esc_key) };
        match new_cfg.save(&self.config_path) {
            Ok(()) => {
                apply_theme(ctx, new_cfg.ui.theme);
                self.store = ConversationStore::new(config::conversations_dir())
                    .with_ephemeral(new_cfg.history.ephemeral)
                    .with_retention_days(new_cfg.history.retention_days);
                let autostart_result = win::set_autostart(new_cfg.ui.start_with_windows);
                self.config = new_cfg;
                self.provider = None;
                self.decision_cache.invalidate_report();
                self.tool_tiers_cache = None;
                self.template_cache = None;
                let _ = self.escalation_breaker();
                if !self.config.backends.escalation.enabled {
                    self.route = Route::Local(LocalRoute::normal());
                }
                self.show_settings = false;
                self.error = None;
                self.refresh_models(ctx);
                self.status = Some(match (secret_result, autostart_result) {
                    (_, Err(e)) => format!("Settings saved, but start-with-Windows failed: {e}"),
                    (Err(e), _) => format!("Settings saved, but the API key could not be stored: {e}"),
                    (Ok(()), Ok(())) => {
                        "Settings saved. Shortcut changes apply after a restart.".into()
                    }
                });
            }
            Err(e) => {
                self.error = Some(e);
                self.settings_draft = Some(draft);
            }
        }
    }

    fn new_conversation(&mut self, ctx: &egui::Context) {
        if self.busy {
            self.cancel_stream(ctx);
        }
        self.conv = Conversation::new();
        self.stream_msg = None;
        // Drop any straggling events from a previous conversation's request.
        self.stream_generation = self.stream_generation.wrapping_add(1);
        self.queued_tools.clear();
        self.pending_confirm = None;
        self.awaiting_async_tool = None;
        self.pending_screen_capture = None;
        self.pending_type = None;
        self.input.clear();
        self.attachments.clear();
        self.image_textures.clear();
        self.image_viewer = None;
        self.error = None;
        self.status = None;
        // + New forgets sticky routing, pinned escalation date/effort and the
        // per-turn escalation guards.
        self.route = Route::Local(LocalRoute::normal());
        self.escalation_attempted = false;
        self.fallback_attempted = false;
        self.escalation_partial = false;
        self.escalation_overrides = None;
        self.escalation_turn = None;
        self.turn_gate = None;
        self.turn_hops.clear();
        self.focus_input = true;
    }

    // ----------------------------------------------------------------- settings UI

    fn settings_ui(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut save_clicked = false;
        let mut cancel_clicked = false;
        let mut check_updates_now = false;
        let mut start_flm_clicked = false;
        let mut restart_flm_clicked = false;
        let mut test_click: Option<EndpointRole> = None;
        let primary_test_text = endpoint_test_text(&self.endpoint_tests.primary);
        let escalation_test_text = endpoint_test_text(&self.endpoint_tests.escalation);
        let decision_test_text = endpoint_test_text(&self.endpoint_tests.decision);
        let backend_busy = self.backend_busy;
        let mut settings_tab = self.settings_tab;
        let mut close_settings = false;
        let viewport = ctx.content_rect().size();
        let dialog = design::dialog_size(ctx, [680.0, 640.0]);
        // Tabs wrap to a second row in a phone-width window, so leave room for it.
        let settings_scroll_h = (dialog[1] - if viewport.x < 420.0 { 210.0 } else { 170.0 })
            .clamp(140.0, 500.0);
        let draft = self.settings_draft.as_mut();
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .title_bar(false)
            .movable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_size(dialog)
            .max_width((viewport.x - 12.0).max(280.0))
            .max_height((viewport.y - 12.0).max(240.0))
            .show(ctx, |ui| {
                let Some(d) = draft else { return };
                let p = Palette::of(ctx);
                ui.horizontal_wrapped(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Settings")
                                .font(design::semibold(18.0))
                                .color(p.foreground),
                        );
                        design::muted(
                            ui,
                            "Configure backends, routing, the interface and shortcuts.",
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if header_button(ui, HeaderIcon::Close, None, "Close settings") {
                            close_settings = true;
                        }
                    });
                });
                ui.add_space(8.0);
                design::tabs(
                    ui,
                    &mut settings_tab,
                    &["Backends", "Routing", "Interface", "Shortcuts"],
                );
                ui.add_space(8.0);
                egui::ScrollArea::vertical().max_height(settings_scroll_h).show(ui, |ui| {
                    match settings_tab {
                        0 => {
                            design::muted(
                                ui,
                                "Three abstract roles. Every endpoint, model id, label, request flag and gate prompt comes from config; nothing is built into the app.",
                            );
                            ui.add_space(4.0);
                    egui::CollapsingHeader::new("Primary backend (default chat)")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Display label");
                                opt_text(ui, &mut d.backends.primary.display_name, "optional; falls back to model id");
                                ui.label("Model");
                                ui.text_edit_singleline(&mut d.backends.primary.model);
                                ui.label("(empty = first model the endpoint lists)");
                            });
                            ui.label("Base URL (any OpenAI-compatible endpoint)");
                            ui.text_edit_singleline(&mut d.backends.primary.base_url);
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Chat path");
                                ui.text_edit_singleline(&mut d.backends.primary.chat_path);
                                ui.label("Models path");
                                ui.text_edit_singleline(&mut d.backends.primary.models_path);
                            });
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("Test endpoint").clicked() {
                                    test_click = Some(EndpointRole::Primary);
                                }
                                if let Some(t) = &primary_test_text {
                                    ui.label(RichText::new(t).small().weak());
                                }
                            });
                            ui.label("Environment variable holding the bearer token (empty = none; the value itself is never stored here)");
                            opt_text(ui, &mut d.backends.primary.api_key_env, "e.g. MY_BACKEND_KEY");
                            if let Some(w) = config::env_var_name_warning(d.backends.primary.api_key_env.as_deref().unwrap_or("")) {
                                let wc = ui.visuals().warn_fg_color;
                                ui.label(RichText::new(w).small().color(wc));
                            }
                            ui.label("API key (optional; stored encrypted with Windows DPAPI, never in config.toml; the environment variable name above wins if both are set)");
                            ui.add(egui::TextEdit::singleline(&mut self.api_key_draft).password(true));
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Thinking parameter (empty = send none)");
                                opt_text(ui, &mut d.backends.primary.thinking_param, "field name");
                                let mut mode = match d.backends.primary.thinking_override {
                                    None => 0,
                                    Some(true) => 1,
                                    Some(false) => 2,
                                };
                                egui::ComboBox::from_id_salt("primary-think-override")
                                    .selected_text(match mode {
                                        1 => "always on",
                                        2 => "always off",
                                        _ => "not sent",
                                    })
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut mode, 0, "not sent");
                                        ui.selectable_value(&mut mode, 1, "always on");
                                        ui.selectable_value(&mut mode, 2, "always off");
                                    });
                                d.backends.primary.thinking_override = match mode {
                                    1 => Some(true),
                                    2 => Some(false),
                                    _ => None,
                                };
                            });
                            ui.checkbox(&mut d.backends.primary.supports_images, "Primary model accepts images");
                            ui.checkbox(&mut d.backends.primary.sanitize_tool_call_args, "Normalize historical tool-call arguments into JSON objects");
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Context tokens");
                                ui.add(egui::DragValue::new(&mut d.backends.primary.context_tokens).range(512..=1_000_000));
                                ui.label("Max answer tokens");
                                ui.add(egui::DragValue::new(&mut d.backends.primary.max_tokens).range(1..=32768));
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Temperature (non-thinking)");
                                ui.add(egui::DragValue::new(&mut d.backends.primary.temperature).range(0.0..=2.0).speed(0.05));
                                ui.label("Thinking");
                                ui.add(egui::DragValue::new(&mut d.backends.primary.thinking_temperature).range(0.0..=2.0).speed(0.05));
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Connect timeout (ms)");
                                ui.add(egui::DragValue::new(&mut d.backends.primary.connect_timeout_ms).range(50..=10000));
                                ui.label("Request (ms)");
                                ui.add(egui::DragValue::new(&mut d.backends.primary.request_timeout_ms).range(1000..=3_600_000));
                            });
                        });
                    egui::CollapsingHeader::new("Escalation backend (optional secondary chat)")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.checkbox(&mut d.backends.escalation.enabled, "Enable the escalation backend");
                            ui.label(RichText::new("The primary backend stays the default; the gate or the primary's escalate tool can hand a turn over. It is never required online at startup.").small().weak());
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("Test endpoint").clicked() {
                                    test_click = Some(EndpointRole::Escalation);
                                }
                                if let Some(t) = &escalation_test_text {
                                    ui.label(RichText::new(t).small().weak());
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Display label");
                                opt_text(ui, &mut d.backends.escalation.display_name, "optional; falls back to model id");
                                ui.label("Model");
                                ui.text_edit_singleline(&mut d.backends.escalation.model);
                            });
                            ui.label("Base URL (OpenAI-compatible; remote or local, may be a private host)");
                            ui.text_edit_singleline(&mut d.backends.escalation.base_url);
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Chat path");
                                ui.text_edit_singleline(&mut d.backends.escalation.chat_path);
                                ui.label("Models path");
                                ui.text_edit_singleline(&mut d.backends.escalation.models_path);
                            });
                            ui.label("Environment variable holding the bearer token (empty = no Authorization header unless an encrypted key is set below)");
                            opt_text(ui, &mut d.backends.escalation.api_key_env, "environment variable name");
                            if let Some(w) = config::env_var_name_warning(d.backends.escalation.api_key_env.as_deref().unwrap_or("")) {
                                let wc = ui.visuals().warn_fg_color;
                                ui.label(RichText::new(w).small().color(wc));
                            }
                            ui.label("API key (optional; stored encrypted with Windows DPAPI, never in config.toml; the environment variable name above wins if both are set)");
                            ui.add(egui::TextEdit::singleline(&mut self.escalation_api_key_draft).password(true));
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Reasoning effort parameter (empty = omit)");
                                opt_text(ui, &mut d.backends.escalation.reasoning_effort_param, "field name");
                                ui.label("Default effort");
                                ui.text_edit_singleline(&mut d.backends.escalation.default_reasoning_effort);
                            });
                            ui.label("Effort levels (comma-separated)");
                            let mut levels = d.backends.escalation.reasoning_effort_levels.join(", ");
                            if ui.text_edit_singleline(&mut levels).changed() {
                                d.backends.escalation.reasoning_effort_levels = levels
                                    .split(',')
                                    .map(|t| t.trim().to_string())
                                    .filter(|t| !t.is_empty())
                                    .collect();
                            }
                            ui.checkbox(&mut d.backends.escalation.reasoning_effort_in_template_kwargs, "Send the effort value inside chat_template_kwargs");
                            ui.checkbox(&mut d.backends.escalation.pin_effort_per_session, "Pin the effort for the session");
                            ui.checkbox(&mut d.backends.escalation.pin_session_date, "Pin current_date in chat_template_kwargs for the session");
                            ui.checkbox(&mut d.backends.escalation.sticky_after_escalation, "Keep follow-up turns in this chat on the escalation backend");
                            ui.checkbox(&mut d.backends.escalation.supports_return_to_primary_tool, "Offer return_to_primary to the escalation model");
                            ui.checkbox(&mut d.backends.escalation.supports_images, "Escalation model accepts images (off = images stripped with a notice)");
                            ui.checkbox(&mut d.backends.escalation.sanitize_tool_call_args, "Normalize historical tool-call arguments into JSON objects");
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Connect timeout (ms)");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.connect_timeout_ms).range(100..=30000));
                                ui.label("First token (ms)");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.first_token_timeout_ms).range(200..=600000));
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Request (ms)");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.request_timeout_ms).range(5000..=3600000));
                                ui.label("Stream idle (ms)");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.stream_idle_timeout_ms).range(500..=120000));
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Temperature");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.temperature).speed(0.05).range(0.0..=2.0));
                                ui.label("top_p");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.top_p).speed(0.01).range(0.0..=1.0));
                                ui.label("top_k (0 = omit)");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.top_k).range(0..=500));
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Max tokens");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.max_tokens).range(256..=65536));
                                ui.label("Retry max tokens");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.retry_max_tokens).range(256..=131072));
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("History cap (tokens; 0 = full history)");
                                ui.add(egui::DragValue::new(&mut d.backends.escalation.history_cap).range(0..=32768));
                            });
                            ui.label("Forwarded tools allow-list (comma-separated; empty or * = every real non-routing tool)");
                            let mut forwarded = d.backends.escalation.forward_tools.join(", ");
                            if ui.text_edit_singleline(&mut forwarded).changed() {
                                d.backends.escalation.forward_tools = forwarded
                                    .split(',')
                                    .map(|t| t.trim().to_string())
                                    .filter(|t| !t.is_empty())
                                    .collect();
                            }
                            ui.label("Extra headers (one `Name: value` per line; sent on every escalation request)");
                            let mut hdrs = d
                                .backends
                                .escalation
                                .extra_headers
                                .iter()
                                .map(|(k, v)| format!("{k}: {v}"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if ui.text_edit_multiline(&mut hdrs).changed() {
                                d.backends.escalation.extra_headers = hdrs
                                    .lines()
                                    .filter_map(|l| l.split_once(':'))
                                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                                    .filter(|(k, _)| !k.is_empty())
                                    .collect();
                            }
                        });
                    ui.collapsing("Backend launcher (optional auto-start)", |ui| {
                        ui.checkbox(
                            &mut d.backends.primary.auto_start,
                            "Start the local runtime with Saccade (loads the model so it's ready)",
                        );
                        ui.label("Executable (empty = `flm` from PATH; a pasted full command is split automatically)");
                        ui.text_edit_singleline(&mut d.backends.primary.executable);
                        ui.label("Arguments (options only, e.g. `-c 32768 --pmode performance`; `{model}` = configured model. `serve <model>` is always added once, and `--port <port>` from the base URL is enforced)");
                        ui.text_edit_singleline(&mut d.backends.primary.arguments);
                        match flm::build_launch(&d.backends.primary) {
                            Ok(l) => {
                                ui.label(RichText::new(format!("Launch: {}", l.command_line())).small().weak());
                            }
                            Err(e) => {
                                ui.label(RichText::new(format!("Launch problem: {e}")).small().color(Color32::from_rgb(240, 120, 100)));
                            }
                        }
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(!backend_busy, egui::Button::new("Start backend"))
                                .on_hover_text("Start the backend with these values if it is not already running")
                                .clicked()
                            {
                                start_flm_clicked = true;
                            }
                            if ui
                                .add_enabled(!backend_busy, egui::Button::new("Restart backend"))
                                .on_hover_text("Stop the running backend process, then start it again with these values")
                                .clicked()
                            {
                                restart_flm_clicked = true;
                            }
                            if backend_busy {
                                ui.label(RichText::new("working…").small().weak());
                            }
                        });
                    });
                        }
                        1 => {
                    egui::CollapsingHeader::new("Decision gate (optional pre-routing)")
                        .default_open(false)
                        .show(ui, |ui| {
                            let dec = &mut d.routing.decision;
                            ui.checkbox(&mut dec.enabled, "Ask the decision endpoint where each new turn should run");
                            ui.label(RichText::new("One lightweight POST with compact state and structured questions; skipped while the chat is sticky on the escalation backend, on manual retries, or while the breaker is open.").small().weak());
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Display label");
                                opt_text(ui, &mut dec.display_name, "optional");
                                ui.label("Model");
                                ui.text_edit_singleline(&mut dec.model);
                            });
                            ui.checkbox(&mut dec.allow_auto_pick_model, "Allow an empty model id (pick the first listed model)");
                            ui.label("Base URL");
                            ui.text_edit_singleline(&mut dec.base_url);
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Gate endpoint");
                                ui.text_edit_singleline(&mut dec.endpoint);
                                ui.label("Models endpoint");
                                ui.text_edit_singleline(&mut dec.models_endpoint);
                            });
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("Test endpoint").clicked() {
                                    test_click = Some(EndpointRole::Decision);
                                }
                                if let Some(t) = &decision_test_text {
                                    ui.label(RichText::new(t).small().weak());
                                }
                            });
                            ui.label("Environment variable holding the bearer token (empty = none)");
                            opt_text(ui, &mut dec.api_key_env, "environment variable name");
                            if let Some(w) = config::env_var_name_warning(dec.api_key_env.as_deref().unwrap_or("")) {
                                let wc = ui.visuals().warn_fg_color;
                                ui.label(RichText::new(w).small().color(wc));
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Escalate threshold");
                                ui.add(egui::DragValue::new(&mut dec.escalate_threshold).speed(0.01).range(0.10..=0.95));
                                ui.label("Full-tools promote prob");
                                ui.add(egui::DragValue::new(&mut dec.full_tools_promote_prob).speed(0.01).range(0.0..=1.0));
                                ui.label("Timeout (ms)");
                                ui.add(egui::DragValue::new(&mut dec.timeout_ms).range(100..=30000));
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Max state chars");
                                ui.add(egui::DragValue::new(&mut dec.max_state_chars).range(200..=16000));
                                ui.label("Probe interval (s)");
                                ui.add(egui::DragValue::new(&mut dec.probe_interval_s).range(1..=600));
                            });
                            ui.checkbox(&mut dec.include_images, "Pass images (PNG/JPEG/WebP) to the gate");
                            ui.label("needs_escalation question");
                            ui.text_edit_multiline(&mut dec.questions.needs_escalation);
                            ui.label("tool_tier instructions");
                            ui.text_edit_multiline(&mut dec.questions.tool_tier.instructions);
                            for key in ["none", "basic", "full"] {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(key);
                                    let mut v = dec.questions.tool_tier.criteria.get(key).cloned().unwrap_or_default();
                                    if ui.text_edit_singleline(&mut v).changed() {
                                        dec.questions.tool_tier.criteria.insert(key.to_string(), v);
                                    }
                                });
                            }
                            ui.checkbox(&mut dec.questions.initial_effort.enabled, "Ask for an initial effort level");
                            ui.label("initial_effort instructions");
                            ui.text_edit_multiline(&mut dec.questions.initial_effort.instructions);
                            for lvl in d.backends.escalation.reasoning_effort_levels.clone() {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(&lvl);
                                    let mut v = dec.questions.initial_effort.criteria.get(&lvl).cloned().unwrap_or_default();
                                    if ui.text_edit_singleline(&mut v).changed() {
                                        dec.questions.initial_effort.criteria.insert(lvl.clone(), v);
                                    }
                                });
                            }
                        });
                    egui::CollapsingHeader::new("Routing, tiers and breaker")
                        .default_open(false)
                        .show(ui, |ui| {
                            let r = &mut d.routing;
                            ui.label("When the escalation backend is unavailable");
                            egui::ComboBox::from_id_salt("offline-fallback-mode")
                                .selected_text(match r.offline_fallback_mode {
                                    config::OfflineMode::StayOnPrimary => "Stay on the primary backend",
                                    config::OfflineMode::ErrorOnly => "Show the error and offer Retry only",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut r.offline_fallback_mode, config::OfflineMode::StayOnPrimary, "Stay on the primary backend");
                                    ui.selectable_value(&mut r.offline_fallback_mode, config::OfflineMode::ErrorOnly, "Show the error and offer Retry only");
                                });
                            ui.label("Tool tiers (comma-separated tool names; `full` accepts `*` for every registered tool)");
                            ui.horizontal_wrapped(|ui| {
                                ui.label("none");
                                let mut v = r.tool_tiers.none.join(", ");
                                if ui.text_edit_singleline(&mut v).changed() {
                                    r.tool_tiers.none = split_list(&v);
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("basic");
                                let mut v = r.tool_tiers.basic.join(", ");
                                if ui.text_edit_singleline(&mut v).changed() {
                                    r.tool_tiers.basic = split_list(&v);
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("full");
                                match &mut r.tool_tiers.full {
                                    config::TierTools::All => {
                                        ui.label("* (every registered tool)");
                                        if ui.button("list explicitly").clicked() {
                                            r.tool_tiers.full = config::TierTools::Only(Vec::new());
                                        }
                                    }
                                    config::TierTools::Only(names) => {
                                        let mut v = names.join(", ");
                                        if ui.text_edit_singleline(&mut v).changed() {
                                            *names = split_list(&v);
                                        }
                                    }
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Tier upgrades per turn");
                                ui.add(egui::DragValue::new(&mut r.max_tier_upgrades_per_turn).range(0..=4));
                                ui.label("Escalation hops per turn");
                                ui.add(egui::DragValue::new(&mut r.max_escalations_per_turn).range(1..=4));
                            });
                            ui.label("Circuit breaker");
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Failures to open");
                                ui.add(egui::DragValue::new(&mut r.breaker.consecutive_failures_to_open).range(1..=10));
                                ui.label("Open cooldown (ms)");
                                ui.add(egui::DragValue::new(&mut r.breaker.open_cooldown_ms).range(100..=120_000));
                                ui.label("Max cooldown (ms)");
                                ui.add(egui::DragValue::new(&mut r.breaker.max_cooldown_ms).range(100..=600_000));
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Probe interval (ms)");
                                ui.add(egui::DragValue::new(&mut r.breaker.probe_interval_ms).range(500..=120_000));
                                ui.label("Probe timeout (ms)");
                                ui.add(egui::DragValue::new(&mut r.breaker.probe_timeout_ms).range(50..=5000));
                            });
                            ui.checkbox(&mut r.breaker.immediate_open_on_hard_net_err, "Open immediately on a hard network error");
                        });

                    ui.separator();
                        }
                        2 => {
                    ui.collapsing("Appearance", |ui| {
                        egui::ComboBox::from_label("Theme")
                            .selected_text(match d.ui.theme {
                                ThemeMode::Dark => "Dark",
                                ThemeMode::Light => "Light",
                                ThemeMode::System => "System",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut d.ui.theme, ThemeMode::Dark, "Dark");
                                ui.selectable_value(&mut d.ui.theme, ThemeMode::Light, "Light");
                                ui.selectable_value(&mut d.ui.theme, ThemeMode::System, "System");
                            });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Width");
                            ui.add(egui::DragValue::new(&mut d.ui.width).range(320.0..=1600.0));
                            ui.label("Max height");
                            ui.add(egui::DragValue::new(&mut d.ui.max_height).range(240.0..=2000.0));
                        });
                        ui.checkbox(
                            &mut d.ui.start_with_windows,
                            "Start with Windows (tray only, hidden until a hotkey)",
                        );
                        ui.label(
                            "Adds a per-user Run entry for the executable that is running now — move the .exe first, then save settings.",
                        );
                        ui.horizontal_wrapped(|ui| {
                            ui.label("New chat after being idle for");
                            ui.add(
                                egui::DragValue::new(&mut d.ui.new_chat_after_minutes).range(0..=240),
                            );
                            ui.label("minutes (0 = never)");
                        });
                        ui.label(
                            "When the next chat happens after this long without returning to Saccade, it starts a fresh conversation; the old one stays in History.",
                        );
                    });
                    ui.collapsing("Updates", |ui| {
                        ui.checkbox(
                            &mut d.ui.auto_update,
                            "Check GitHub Releases at startup and install a newer build automatically",
                        );
                        ui.label(format!("This build: {}", update::CURRENT_VERSION));
                        ui.label("The check contacts api.github.com; nothing is sent except the User-Agent. A newer release is downloaded, swapped in, and Saccade restarts.");
                        if ui.button("Check for updates now").clicked() {
                            check_updates_now = true;
                        }
                    });
                    ui.collapsing("Screenshots", |ui| {
                        egui::ComboBox::from_label("Format")
                            .selected_text(match d.screenshot.format {
                                ScreenshotFormat::Jpeg => "JPEG",
                                ScreenshotFormat::Png => "PNG",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut d.screenshot.format, ScreenshotFormat::Jpeg, "JPEG");
                                ui.selectable_value(&mut d.screenshot.format, ScreenshotFormat::Png, "PNG");
                            });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("JPEG quality");
                            ui.add(egui::DragValue::new(&mut d.screenshot.jpeg_quality).range(1..=100));
                            ui.label("Max edge (px)");
                            ui.add(egui::DragValue::new(&mut d.screenshot.max_edge).range(200..=8000));
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Max area");
                            let mut mp = d.screenshot.max_pixels as f32 / 1_048_576.0;
                            if ui
                                .add(
                                    egui::DragValue::new(&mut mp)
                                        .speed(0.5)
                                        .range(0.0625..=64.0)
                                        .suffix(" MP"),
                                )
                                .on_hover_text(
                                    "Pixel-area cap (width × height). Default 4,096,000 px = 2560×1600 (2K); images are scaled down preserving aspect ratio to fit both caps.",
                                )
                                .changed()
                            {
                                d.screenshot.max_pixels = (mp * 1_048_576.0).round() as u32;
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Gemma 4 visual tokens");
                            let label = |v: u32| match v {
                                0 => "model default (280)".to_string(),
                                v => format!("{v} tokens"),
                            };
                            egui::ComboBox::from_id_salt("gemma4_image_tokens")
                                .selected_text(label(d.screenshot.image_max_tokens))
                                .show_ui(ui, |ui| {
                                    for v in [0u32, 70, 140, 280, 560, 1120] {
                                        ui.selectable_value(&mut d.screenshot.image_max_tokens, v, label(v));
                                    }
                                });
                            ui.label("sent as image-max-tokens to Gemma4 / Nemotron E4B");
                        });
                        ui.checkbox(&mut d.screenshot.include_window_metadata, "Include window name in attachment label");
                    });
                    ui.collapsing("History and privacy", |ui| {
                        ui.checkbox(&mut d.history.enabled, "Save conversations on this machine");
                        ui.checkbox(&mut d.history.ephemeral, "Ephemeral mode (never write conversations to disk)");
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Keep for (days)");
                            ui.add(egui::DragValue::new(&mut d.history.retention_days).range(1..=3650));
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Send at most");
                            ui.add(egui::DragValue::new(&mut d.history.max_tokens).range(0..=8192));
                            ui.label("tokens of prior conversation (0 = no extra cap)");
                        });
                        ui.checkbox(&mut d.logging.enabled, "Diagnostic log (no conversation content)");
                    });
                        }
                        _ => {
                    ui.collapsing("Global shortcuts (restart to apply)", |ui| {
                        ui.label("Open");
                        ui.text_edit_singleline(&mut d.shortcuts.open);
                        ui.label("Open with active-window screenshot");
                        ui.text_edit_singleline(&mut d.shortcuts.screenshot);
                        ui.label("Capture region");
                        ui.text_edit_singleline(&mut d.shortcuts.region);
                        ui.label("Capture selected text");
                        ui.text_edit_singleline(&mut d.shortcuts.selection);
                        ui.label("Solve this problem (capture window, ask, send immediately)");
                        ui.text_edit_singleline(&mut d.shortcuts.solve);
                    });
                                        ui.collapsing("System prompt", |ui| {
                                            ui.add(
                                                egui::TextEdit::multiline(&mut d.system_prompt)
                                                    .desired_rows(6)
                                                    .desired_width(f32::INFINITY),
                                            );
                                        });
                        }
                    }
                });
                design::separator(ui);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if design::button(ui, "Save", ButtonVariant::Default).clicked() {
                        save_clicked = true;
                    }
                    if design::button(ui, "Cancel", ButtonVariant::Outline).clicked() {
                        cancel_clicked = true;
                    }
                });
            });
        self.settings_tab = settings_tab;
        if close_settings {
            self.show_settings = false;
            self.settings_draft = None;
            self.error = None;
            open = false;
        }
        self.show_settings = open;
        if start_flm_clicked || restart_flm_clicked {
            // Use the Settings draft so the buttons act on unsaved edits too.
            let backend = self
                .settings_draft
                .as_ref()
                .map(|d| d.backends.primary.clone())
                .unwrap_or_else(|| self.config.backends.primary.clone());
            self.manual_flm_action(backend, restart_flm_clicked, ctx);
        }
        if let Some(role) = test_click {
            self.start_endpoint_test(role, ctx);
        }
        if check_updates_now && !save_clicked {
            // Keep the draft; the check does not close Settings.
            self.status = Some("Checking GitHub for updates…".into());
            self.start_update_check(ctx, true);
        }
        if cancel_clicked {
            self.show_settings = false;
            self.settings_draft = None;
            self.error = None;
        }
        if save_clicked {
            self.apply_settings(ctx);
        }
        if !self.show_settings && self.settings_draft.is_some() && !save_clicked {
            self.settings_draft = None;
        }
    }

    fn history_ui(&mut self, ctx: &egui::Context) {
        let mut open = self.show_history;
        let mut close_history = false;
        let mut load_id: Option<String> = None;
        let mut delete_id: Option<String> = None;
        let mut clear_all = false;
        let metas = self.store.list();
        let query = self.history_query.trim().to_lowercase();
        let filtered: Vec<_> = metas
            .iter()
            .filter(|m| {
                query.is_empty()
                    || m.title.to_lowercase().contains(&query)
                    || m.updated_at.to_lowercase().contains(&query)
            })
            .collect();
        let p = Palette::of(ctx);
        let viewport = ctx.content_rect().size();
        let dialog = design::dialog_size(ctx, [480.0, 560.0]);
        let history_scroll_h = (dialog[1] - 190.0).clamp(120.0, 380.0);
        egui::Window::new("History")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .title_bar(false)
            .movable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_size(dialog)
            .max_width((viewport.x - 12.0).max(280.0))
            .max_height((viewport.y - 12.0).max(240.0))
            .show(ctx, |ui| {
                ui.set_min_width((dialog[0] - 40.0).max(240.0));
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("History")
                                .font(design::semibold(18.0))
                                .color(p.foreground),
                        );
                        design::muted(
                            ui,
                            "Search and reopen saved conversations on this machine.",
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if header_button(ui, HeaderIcon::Close, None, "Close history") {
                            close_history = true;
                        }
                    });
                });
                ui.add_space(8.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.history_query)
                        .hint_text("Search conversations…"),
                );
                ui.add_space(6.0);
                if metas.is_empty() {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("No saved conversations")
                            .font(design::semibold(12.5))
                            .color(p.foreground),
                    );
                    design::muted(
                        ui,
                        "Conversations will appear here after you send a message.",
                    );
                } else if filtered.is_empty() {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("No matching conversations")
                            .font(design::semibold(12.5))
                            .color(p.foreground),
                    );
                    design::muted(ui, "Try a different search term.");
                } else {
                    egui::ScrollArea::vertical()
                        .max_height(history_scroll_h)
                        .show(ui, |ui| {
                            for m in &filtered {
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                            ui.vertical(|ui| {
                                                let max_title =
                                                    (ui.available_width() - 132.0).max(80.0);
                                                let shown_title = crate::header::truncate_text_to_width(
                                                    ui,
                                                    &m.title,
                                                    &design::semibold(12.5),
                                                    max_title,
                                                );
                                                ui.label(
                                                    RichText::new(shown_title)
                                                        .font(design::semibold(12.5))
                                                        .color(p.foreground),
                                                );
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{} · {} messages",
                                                        m.updated_at, m.message_count
                                                    ))
                                                    .font(design::regular(10.5))
                                                    .color(p.muted_foreground),
                                                );
                                            });
                                            ui.with_layout(
                                                egui::Layout::right_to_left(
                                                    egui::Align::Center,
                                                ),
                                                |ui| {
                                                    if design::button_sm(
                                                        ui,
                                                        "Delete",
                                                        ButtonVariant::Ghost,
                                                    )
                                                    .on_hover_text("Delete this conversation")
                                                    .clicked()
                                                    {
                                                        delete_id = Some(m.id.clone());
                                                    }
                                                    if design::button_sm(
                                                        ui,
                                                        "Open",
                                                        ButtonVariant::Outline,
                                                    )
                                                    .on_hover_text("Open")
                                                    .clicked()
                                                    {
                                                        load_id = Some(m.id.clone());
                                                    }
                                                },
                                            );
                                        });
                                design::separator(ui);
                            }
                        });
                }
                design::separator(ui);
                ui.horizontal(|ui| {
                    if design::button(ui, "Clear all history", ButtonVariant::Destructive).clicked() {
                        clear_all = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if design::button(ui, "Close", ButtonVariant::Outline).clicked() {
                            close_history = true;
                        }
                    });
                });
            });
        if close_history {
            open = false;
            self.history_query.clear();
        }
        self.show_history = open;
        if let Some(id) = delete_id {
            let _ = self.store.delete(&id);
        }
        if clear_all {
            let _ = self.store.clear();
        }
        if let Some(id) = load_id {
            if let Some(conv) = self.store.load(&id) {
                // Never swap a conversation out from under a running stream.
                if self.busy {
                    self.cancel_stream(ctx);
                }
                self.conv = conv;
                self.stream_msg = None;
                self.queued_tools.clear();
                self.pending_confirm = None;
                self.show_history = false;
                self.history_query.clear();
                self.image_textures.clear();
                self.image_viewer = None;
                self.error = None;
                self.status = None;
                ctx.request_repaint();
            }
        }
    }

    // ----------------------------------------------------------------- messages UI

    fn message_ui(&mut self, ui: &mut egui::Ui, idx: usize) {
        let msg = self.conv.messages[idx].clone();
        let mut open_preview: Option<ImageAttachment> = None;
        let is_last_assistant = self
            .conv
            .messages
            .iter()
            .rposition(|m| m.role == Role::Assistant)
            == Some(idx);
        let escalated_label = config::escalation_label(&self.config.backends.escalation);
        let has_last_user = self.conv.messages[..idx]
            .iter()
            .rev()
            .any(|m| m.role == Role::User);
        let p = Palette::of(ui.ctx());
        let ctx = ui.ctx().clone();
        match msg.role {
            Role::User => {
                let max_w = (ui.available_width() * 0.84).clamp(180.0, 580.0);
                ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                    ui.label(
                        RichText::new("You")
                            .font(design::semibold(10.5))
                            .color(p.muted_foreground),
                    );
                    egui::Frame::NONE
                        .fill(p.muted)
                        .corner_radius(egui::CornerRadius::same(12))
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_max_width(max_w);
                            if !msg.images.is_empty() {
                                ui.horizontal_wrapped(|ui| {
                                    for im in &msg.images {
                                        if image_thumb_max(
                                            &mut self.image_textures,
                                            ui,
                                            im,
                                            egui::vec2(140.0, 96.0),
                                        ) {
                                            open_preview = Some(im.clone());
                                        }
                                        let label = im
                                            .label
                                            .clone()
                                            .unwrap_or_else(|| format!("image {}×{}", im.width, im.height));
                                        ui.label(
                                            RichText::new(format!("Image: {label}"))
                                                .font(design::regular(10.5))
                                                .color(p.muted_foreground),
                                        );
                                    }
                                });
                                ui.add_space(3.0);
                            }
                            if !msg.content.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&msg.content)
                                            .font(design::regular(13.5))
                                            .color(p.foreground),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                });
            }
            Role::Assistant => {
                // Flat answer row: no surrounding card, no badge pile. The
                // human route line and one details fold replace the old tiles.
                ui.scope(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Assistant")
                                .font(design::semibold(12.5))
                                .color(p.foreground),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if !msg.content.is_empty()
                                    && design::button_sm(ui, "Copy", ButtonVariant::Ghost)
                                        .on_hover_text("Copy the answer text")
                                        .clicked()
                                {
                                    ui.ctx().copy_text(msg.content.clone());
                                }
                            },
                        );
                    });
                    if let Some(t) = &msg.trace {
                        let live = self.busy && self.stream_msg == Some(idx);
                        let mut line = t.human_summary();
                        if live {
                            line.push_str(" · streaming…");
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(line)
                                    .font(design::regular(11.5))
                                    .color(p.muted_foreground),
                            )
                            .wrap(),
                        );
                        let details = t.human_detail_lines();
                        if !details.is_empty() {
                            egui::CollapsingHeader::new(
                                RichText::new("How this was answered")
                                    .font(design::regular(11.5))
                                    .color(p.muted_foreground),
                            )
                            .id_salt(("answer-details", idx))
                            .default_open(false)
                            .show(ui, |ui| {
                                ui.indent(("answer-details-body", idx), |ui| {
                                    for line in &details {
                                        let heading = line.ends_with(':') && !line.contains(". ");
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(line.as_str())
                                                    .font(if heading {
                                                        design::semibold(11.5)
                                                    } else {
                                                        design::regular(11.5)
                                                    })
                                                    .color(p.muted_foreground),
                                            )
                                            .wrap(),
                                        );
                                    }
                                });
                            });
                        }
                    } else if let Some(src) = msg.source.as_deref().filter(|s| !s.trim().is_empty()) {
                        ui.label(
                            RichText::new(src)
                                .font(design::regular(11.5))
                                .color(p.muted_foreground),
                        );
                    }
                    if let Some(n) = msg.notice.as_deref() {
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(n)
                                    .font(design::regular(11.5))
                                    .color(p.warning),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(r) = &msg.reasoning {
                        if !r.trim().is_empty() {
                            egui::CollapsingHeader::new(
                                RichText::new("Reasoning")
                                    .font(design::regular(11.5))
                                    .color(p.muted_foreground),
                            )
                            .id_salt(("reasoning", idx))
                            .default_open(false)
                            .show(ui, |ui| {
                                ui.indent(("reasoning-body", idx), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(r.as_str())
                                                .font(design::regular(12.0))
                                                .color(p.muted_foreground),
                                        )
                                        .wrap(),
                                    );
                                });
                            });
                        }
                    }
                    ui.add_space(4.0);
                    if !msg.content.trim().is_empty() {
                        render_markdown(ui, &mut self.md_cache, &msg.content, &self.sources);
                    } else if msg.tool_calls.is_empty() && self.busy {
                        design::muted(ui, "…");
                    }
                    for call in &msg.tool_calls {
                        let summary = call_summary(&call.function.name, &call.function.arguments);
                        egui::CollapsingHeader::new(
                            RichText::new(format!("Tool · {summary}"))
                                .font(design::regular(11.5))
                                .color(p.muted_foreground),
                        )
                        .id_salt(("call", idx, call.id.as_str()))
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.indent(("call-body", idx, call.id.as_str()), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(call.function.arguments.as_str())
                                            .font(design::mono(11.0))
                                            .color(p.muted_foreground),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                    }
                    // Escalation controls on the most recent assistant turn only:
                    // manual override, truncation recovery, and Back to Local.
                    if is_last_assistant && !self.busy && has_last_user {
                        let truncation = msg
                            .notice
                            .as_deref()
                            .map(|n| n.contains("Reasoning hit max_tokens"))
                            .unwrap_or(false);
                        let primary_label_now = config::backend_label(&self.config.backends.primary);
                        let show_retry_primary = self.config.backends.escalation.enabled
                            && msg.source.as_deref() != Some(escalated_label.as_str());
                        let show_retry_on_primary = msg.retryable
                            && matches!(self.route, Route::Local(_))
                            && msg.source.as_deref() == Some(escalated_label.as_str())
                            && self.config.backends.escalation.enabled;
                        let show_retry_full = matches!(self.route, Route::Local(_))
                            && msg.source.as_deref() == Some(primary_label_now.as_str());
                        let show_back = (self.conv.escalation.sticky
                            || matches!(self.route, Route::Escalated)
                            || msg.source.as_deref() == Some(escalated_label.as_str()))
                            && self.config.backends.escalation.enabled;
                        let any_actions = truncation
                            || show_retry_primary
                            || show_retry_on_primary
                            || show_retry_full
                            || show_back;
                        if any_actions {
                            ui.add_space(4.0);
                            design::separator(ui);
                            ui.horizontal_wrapped(|ui| {
                                if truncation {
                                    if design::button_sm(
                                        ui,
                                        "Retry with max_tokens 16384",
                                        ButtonVariant::Outline,
                                    )
                                    .clicked()
                                    {
                                        self.retry_turn_on_escalation(
                                            Some(EscalationOverrides {
                                                max_tokens: Some(16384),
                                                reasoning_effort: None,
                                            }),
                                            "manual",
                                            "truncation_retry",
                                            &ctx,
                                        );
                                    }
                                    if design::button_sm(
                                        ui,
                                        "Retry with effort medium",
                                        ButtonVariant::Outline,
                                    )
                                    .clicked()
                                    {
                                        self.retry_turn_on_escalation(
                                            Some(EscalationOverrides {
                                                max_tokens: None,
                                                reasoning_effort: Some("medium".to_string()),
                                            }),
                                            "manual",
                                            "truncation_retry",
                                            &ctx,
                                        );
                                    }
                                }
                                if show_retry_primary
                                    && design::button_sm(
                                        ui,
                                        &format!("Retry on {escalated_label}"),
                                        ButtonVariant::Outline,
                                    )
                                    .on_hover_text(format!(
                                        "Re-run this turn's raw user message on {escalated_label}"
                                    ))
                                    .clicked()
                                {
                                    self.retry_turn_on_escalation(
                                        None,
                                        "manual",
                                        "retry_on_escalation",
                                        &ctx,
                                    );
                                }
                                if show_retry_on_primary
                                    && design::button_sm(
                                        ui,
                                        &format!("Retry on {primary_label_now}"),
                                        ButtonVariant::Outline,
                                    )
                                    .clicked()
                                {
                                    self.retry_on_primary(&ctx);
                                }
                                if show_retry_full
                                    && design::button_sm(
                                        ui,
                                        "Retry with Full Tools",
                                        ButtonVariant::Outline,
                                    )
                                    .on_hover_text(
                                        "Re-ask this turn on the primary backend with every registered tool",
                                    )
                                    .clicked()
                                {
                                    self.retry_with_full_tools(&ctx);
                                }
                                if show_back
                                    && design::button_sm(
                                        ui,
                                        &format!("Back to {primary_label_now}"),
                                        ButtonVariant::Ghost,
                                    )
                                    .on_hover_text(format!(
                                        "Leave {escalated_label} for this chat and reset the pinned date/effort"
                                    ))
                                    .clicked()
                                {
                                    self.back_to_local(&ctx);
                                }
                            });
                        }
                    }
                });
            }
            Role::Tool => {
                ui.indent(("tool-row", idx), |ui| {
                    if !msg.images.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            for im in &msg.images {
                                if image_thumb_max(
                                    &mut self.image_textures,
                                    ui,
                                    im,
                                    egui::vec2(150.0, 100.0),
                                ) {
                                    open_preview = Some(im.clone());
                                }
                                ui.label(
                                    RichText::new(format!(
                                        "Image: {}",
                                        im.label.clone().unwrap_or_else(|| "screen capture".into())
                                    ))
                                    .font(design::regular(10.5))
                                    .color(p.muted_foreground),
                                );
                            }
                        });
                        ui.add_space(3.0);
                    }
                    let content = msg.content.clone();
                    egui::CollapsingHeader::new(
                        RichText::new("Tool result")
                            .font(design::regular(11.5))
                            .color(p.muted_foreground),
                    )
                    .id_salt(("tool", idx))
                    .default_open(false)
                    .show(ui, |ui| {
                        render_markdown(ui, &mut self.md_cache, &content, &self.sources);
                    });
                });
            }
            Role::System => {
                ui.label(
                    RichText::new(msg.content.as_str())
                        .font(design::regular(11.5))
                        .color(p.muted_foreground),
                );
            }
        }
        if let Some(im) = open_preview {
            self.image_viewer = Some(ImagePreview { att: im });
        }
        ui.add_space(8.0);
    }

    /// Full-size window showing the exact image the model received (already
    /// resized/encoded with the current screenshot settings).
    fn image_viewer_ui(&mut self, ctx: &egui::Context) {
        let Some(viewer) = self.image_viewer.take() else {
            return;
        };
        let mut open = true;
        egui::Window::new("Image the model saw")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([760.0, 560.0])
            .show(ctx, |ui| {
                let label = viewer
                    .att
                    .label
                    .clone()
                    .unwrap_or_else(|| "screen capture".into());
                ui.label(RichText::new(label).strong());
                ui.label(
                    RichText::new(format!(
                        "Sent copy: {}×{} px · {} · ~{} KB — decoded from the attachment the model received (resize, encode and quality settings already applied).",
                        viewer.att.width,
                        viewer.att.height,
                        viewer.att.mime,
                        attachment_kb(&viewer.att)
                    ))
                    .small(),
                );
                ui.separator();
                if let Some(tex) = preview_texture(&mut self.image_textures, ui.ctx(), &viewer.att) {
                    let w = viewer.att.width.max(1) as f32;
                    let h = viewer.att.height.max(1) as f32;
                    let avail = ui.available_size();
                    let scale = (avail.x / w).min(avail.y / h).clamp(0.05, 3.0);
                    egui::ScrollArea::both().show(ui, |ui| {
                        ui.add(
                            egui::Image::new(&tex)
                                .fit_to_exact_size(egui::vec2(w * scale, h * scale)),
                        );
                    });
                } else {
                    ui.label("The image could not be decoded.");
                }
            });
        if open {
            self.image_viewer = Some(viewer);
        }
    }
}

/// Confirmation/summary line for any tool, including research tools.
fn call_summary(name: &str, arguments: &str) -> String {
    if crate::research::is_research_tool(name) {
        if let Some(s) = crate::research::display_call(name, arguments) {
            return s;
        }
    }
    tools::display_call(name, arguments)
}

/// Callback for egui_commonmark: the bool is `inline` (true for `$...$`,
/// false for `$$...$$`), the opposite of our `display` flag.
fn render_math(ui: &mut egui::Ui, latex: &str, inline: bool) {
    let color = ui.visuals().text_color();
    let body = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .map(|f| f.size)
        .unwrap_or(13.0);
    if inline {
        let _ = crate::latex::show_latex(ui, latex, body, color, false);
    } else {
        let _ = crate::latex::show_latex(ui, latex, body * 1.18, color, true);
    }
}

#[cfg(windows)]
fn render_plot_block(ui: &mut egui::Ui, code: String) {
    use egui_plot::{Legend, Line, Plot, PlotPoints};
    let spec = match crate::plot_spec::PlotSpec::parse(&code) {
        Ok(s) => s,
        Err(e) => {
            ui.label(RichText::new(format!("Chart could not be drawn: {e}")).small().weak());
            return;
        }
    };
    let id = code.chars().take(48).collect::<String>();
    if let Some(t) = &spec.title {
        ui.label(RichText::new(t.as_str()).strong());
    }
    let mut plot = Plot::new(("saccade-plot", id))
        .height(240.0)
        .allow_zoom(true)
        .allow_drag(true)
        .legend(Legend::default());
    if let Some(x) = &spec.x_label {
        plot = plot.x_axis_label(x.clone());
    }
    if let Some(y) = &spec.y_label {
        plot = plot.y_axis_label(y.clone());
    }
    let colors = [
        Color32::from_rgb(0x4f, 0x9c, 0xff),
        Color32::from_rgb(0xff, 0x8c, 0x42),
        Color32::from_rgb(0x62, 0xc7, 0x6c),
        Color32::from_rgb(0xe0, 0x6c, 0xe0),
        Color32::from_rgb(0xe6, 0xc8, 0x4a),
        Color32::from_rgb(0x4d, 0xd0, 0xe0),
        Color32::from_rgb(0xe0, 0x5c, 0x5c),
        Color32::from_rgb(0x9c, 0x8c, 0xe0),
    ];
    let series = spec.series.clone();
    plot.show(ui, |plot_ui| {
        for (i, s) in series.iter().enumerate() {
            let pts: Vec<[f64; 2]> = s.points.clone();
            let name = s.name.clone().unwrap_or_else(|| format!("series {}", i + 1));
            let mut line = Line::new(name, PlotPoints::from(pts));
            let color = s
                .color
                .as_deref()
                .and_then(parse_color_hex)
                .unwrap_or(colors[i % colors.len()]);
            line = line.stroke(egui::Stroke::new(1.7, color));
            plot_ui.line(line);
        }
    });
}

#[cfg(windows)]
fn parse_color_hex(hex: &str) -> Option<Color32> {
    let h = hex.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some(Color32::from_rgb(r, g, b))
}

fn render_markdown(ui: &mut egui::Ui, cache: &mut CommonMarkCache, text: &str, sources: &HashMap<String, String>) {
    let linked = crate::citations::linkify_citations(text, sources);
    let math_fn: &egui_commonmark::RenderMathFn = &render_math;
    let mut viewer = CommonMarkViewer::new().render_math_fn(Some(math_fn));
    #[cfg(windows)]
    {
        let plot_fn: &egui_commonmark::RenderCodeBlockFn = &render_plot_block;
        viewer = viewer
            .render_codeblock_fn(crate::plot_spec::FENCE_LANGS[0], Some(plot_fn))
            .render_codeblock_fn(crate::plot_spec::FENCE_LANGS[1], Some(plot_fn));
    }
    let _ = &linked;
    viewer.show(ui, cache, &linked);
}

impl eframe::App for SaccadeApp {
    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root_ui.ctx().clone();
        let ctx = &ctx;
        // Close (X) hides to tray instead of quitting; the tray menu owns quit.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(ctx);
            return;
        }

        self.poll_events(ctx);

        // An approved screen-capture tool call: the window was hidden at the end
        // of the previous frame, so capture now with the window out of the shot.
        if let Some(id) = self.pending_screen_capture.take() {
            self.run_screen_capture(id, ctx);
        }
        // An approved type_text call: switch to the user's window, type, return.
        if let Some(pending) = self.pending_type.take() {
            self.run_type_text(pending, ctx);
        }

        // Second attempt at raising, now that the show command has been applied.
        if self.raise_pending {
            self.raise_pending = false;
            if self.visible {
                win::force_foreground_own_window();
            }
        }

        // Global Escape dismisses the window and returns focus.
        if self.visible
            && ctx.input(|i| i.key_pressed(egui::Key::Escape))
            && !self.show_settings
            && !self.show_history
            && self.pending_confirm.is_none()
        {
            self.dismiss(ctx);
            return;
        }

        // Dropped image files become attachments (never auto-sent).
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        for p in dropped {
            self.attach_file_path(&p);
        }

        let mut flm_clicked = false;
        let mut prompt_screenshot = false;
        let mut header_selection = HeaderSelection::default();
        let header_p = Palette::of(ctx);
        // Vertical chrome budget: a phone-shaped window must keep most of its
        // height for the conversation, so the header and composer compact when
        // the window is short (see `layout::chrome_plan`).
        let content_size = ctx.content_rect().size();
        let plan = crate::layout::chrome_plan(content_size.x, content_size.y);
        let narrow_header = plan.narrow;
        let tight_window = plan.tight;
        let header_pad = if narrow_header { 8 } else { 12 };
        egui::Panel::top("header")
            .frame(
                egui::Frame::NONE
                    .fill(header_p.card)
                    .inner_margin(egui::Margin::symmetric(header_pad, if narrow_header { 6 } else { 8 })),
            )
            .show(root_ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                if plan.compact_header {
                    // Short window: one header row instead of two, so the
                    // conversation is not starved of height.
                    ui.horizontal(|ui| {
                        header_mark(ui, 24.0);
                        let icons_w = 70.0 + 4.0 * 30.0 + 5.0 * 6.0;
                        let sel_w = (ui.available_width() - icons_w).max(160.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(sel_w, 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_width(sel_w);
                                let (selection, _) = header_selector_row(
                                    ui,
                                    self.config.research.mode,
                                    &self.config.backends.primary.model,
                                    &self.models,
                                    self.models_loading,
                                    self.models_error.as_deref(),
                                    self.tps_marker_text().as_deref(),
                                    self.busy,
                                );
                                header_selection = selection;
                            },
                        );
                        self.header_actions(ui, &mut flm_clicked);
                    });
                } else {
                    // One quiet bar: brand mark, title (when there is room) and
                    // the window/session actions. No chips or separate tiles.
                    ui.horizontal(|ui| {
                        let mark = if narrow_header { 24.0 } else { 28.0 };
                        header_mark(ui, mark);
                        if !narrow_header {
                            ui.label(
                                RichText::new("Saccade")
                                    .font(design::semibold(15.0))
                                    .color(header_p.foreground),
                            );
                        }
                        self.header_actions(ui, &mut flm_clicked);
                    });

                    // Search mode, model selector and live decode speed.
                    let (selection, _row_layout) = header_selector_row(
                        ui,
                        self.config.research.mode,
                        &self.config.backends.primary.model,
                        &self.models,
                        self.models_loading,
                        self.models_error.as_deref(),
                        self.tps_marker_text().as_deref(),
                        self.busy,
                    );
                    header_selection = selection;
                }

                // A single plain-language route line replaces the old stack of
                // status tiles. It only appears when something needs saying.
                let escalated_route = matches!(self.route, Route::Escalated);
                let primary_label = config::backend_label(&self.config.backends.primary);
                let esc_label_hdr = config::escalation_label(&self.config.backends.escalation);
                if self.config.backends.escalation.enabled
                    && (self.conv.escalation.sticky || escalated_route)
                {
                    ui.horizontal_wrapped(|ui| {
                        let marker = if self.conv.escalation.sticky {
                            format!("Pinned to {esc_label_hdr}")
                        } else {
                            format!("Using {esc_label_hdr}")
                        };
                        ui.label(
                            RichText::new(marker)
                                .font(design::regular(11.5))
                                .color(header_p.info),
                        );
                        if design::button_sm(
                            ui,
                            &format!("Back to {primary_label}"),
                            ButtonVariant::Ghost,
                        )
                        .on_hover_text(format!(
                            "Leave {esc_label_hdr} for this chat and reset the session date/effort"
                        ))
                        .clicked()
                        {
                            self.back_to_local(ctx);
                        }
                    });
                }

                if self.config.backends.escalation.enabled {
                    let breaker_note = match self.breaker_state() {
                        Some(BreakerUiState::Offline { reason, retry_in_s }) => Some(format!(
                            "{esc_label_hdr} offline — {} (retrying in {:.0}s)",
                            trace::human_phrase(reason.as_str()),
                            retry_in_s.max(0.0)
                        )),
                        Some(BreakerUiState::Unknown) => {
                            Some(format!("{esc_label_hdr}: checking availability…"))
                        }
                        _ => None,
                    };
                    if let Some(note) = breaker_note {
                        ui.label(
                            RichText::new(note)
                                .font(design::regular(11.5))
                                .color(header_p.warning),
                        );
                    }
                }
                if self.config.routing.decision.enabled {
                    if let Some(status) = self
                        .decision_cache
                        .last
                        .as_ref()
                        .map(|r| r.status)
                    {
                        match status {
                            decision::ProbeStatus::Missing => {
                                let dec_label = config::decision_label(&self.config.routing.decision);
                                ui.label(
                                    RichText::new(format!(
                                        "Decision gate model {dec_label} is missing — routing without the gate"
                                    ))
                                    .font(design::regular(11.5))
                                    .color(header_p.warning),
                                );
                            }
                            decision::ProbeStatus::Error => {
                                ui.label(
                                    RichText::new("Decision gate error — routing without the gate")
                                        .font(design::regular(11.5))
                                        .color(header_p.destructive),
                                );
                            }
                            _ => {}
                        }
                    }
                }
                if plan.show_status {
                    if let Some(st) = self.status.clone() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(st)
                                    .font(design::regular(11.5))
                                    .color(header_p.muted_foreground),
                            )
                            .wrap(),
                        );
                    }
                }
                if let Some(err) = self.error.clone() {
                    design::alert(ui, AlertTone::Destructive, "Backend error", Some(&err));
                }
                if !tight_window {
                    design::separator(ui);
                }
            });
        if let Some(mode) = header_selection.mode {
            self.config.research.mode = mode;
            if let Err(e) = self.config.save(&self.config_path) {
                self.error = Some(format!("mode not saved: {e}"));
            }
        }
        if header_selection.refresh_list {
            self.models_error = None;
            self.refresh_models(ctx);
        }
        if let Some(m) = header_selection.model {
            if m != self.config.backends.primary.model {
                self.config.backends.primary.model = m.clone();
                self.status = Some(format!("Model: {m}"));
                if let Err(e) = self.config.save(&self.config_path) {
                    self.error = Some(format!("model not saved: {e}"));
                }
            }
        }
        if flm_clicked {
            // Restart handles both cases: a running FLM is stopped first; if
            // nothing runs, it simply starts the backend.
            let backend = self.config.backends.primary.clone();
            self.manual_flm_action(backend, true, ctx);
        }
        let chrome_p = Palette::of(ctx);
        let narrow_composer = plan.narrow;
        egui::Panel::bottom("composer")
            .frame(
                egui::Frame::NONE
                    .fill(chrome_p.background)
                    .inner_margin(egui::Margin::symmetric(
                        if narrow_composer { 8 } else { 12 },
                        if tight_window || narrow_composer { 6 } else { 10 },
                    )),
            )
            .show(root_ui, |ui| {
                // Composer card: borderless textarea inside one shadcn Input-like surface.
                egui::Frame::NONE
                    .fill(chrome_p.card)
                    .stroke(egui::Stroke::new(1.0, chrome_p.border))
                    .corner_radius(egui::CornerRadius::same(if narrow_composer { 10 } else { 12 }))
                    .inner_margin(egui::Margin::symmetric(
                        if narrow_composer { 8 } else { 12 },
                        if tight_window || narrow_composer { 8 } else { 10 },
                    ))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());

                        // Attachment chips (indicator before anything is sent).
                        if !self.attachments.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                let mut remove: Option<usize> = None;
                                let mut open_preview: Option<ImageAttachment> = None;
                                for (i, att) in self.attachments.iter().enumerate() {
                                    let label = att
                                        .label
                                        .clone()
                                        .unwrap_or_else(|| format!("image {}×{}", att.width, att.height));
                                    egui::Frame::NONE
                                        .fill(chrome_p.muted)
                                        .stroke(egui::Stroke::new(1.0, chrome_p.border))
                                        .corner_radius(egui::CornerRadius::same(design::RADIUS_MD))
                                        .inner_margin(egui::Margin::same(6))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                if image_thumb_max(
                                                    &mut self.image_textures,
                                                    ui,
                                                    att,
                                                    if narrow_composer {
                                                        egui::vec2(64.0, 40.0)
                                                    } else {
                                                        egui::vec2(96.0, 54.0)
                                                    },
                                                ) {
                                                    open_preview = Some(att.clone());
                                                }
                                                ui.vertical(|ui| {
                                                    ui.label(
                                                        RichText::new(&label)
                                                            .font(design::semibold(11.5))
                                                            .color(chrome_p.foreground),
                                                    );
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{}×{}",
                                                            att.width, att.height
                                                        ))
                                                        .font(design::regular(10.5))
                                                        .color(chrome_p.muted_foreground),
                                                    );
                                                    if design::button_sm(
                                                        ui,
                                                        "Remove",
                                                        ButtonVariant::Ghost,
                                                    )
                                                    .on_hover_text("Remove attachment")
                                                    .clicked()
                                                    {
                                                        remove = Some(i);
                                                    }
                                                });
                                            });
                                        });
                                }
                                if let Some(im) = open_preview {
                                    self.image_viewer = Some(ImagePreview { att: im });
                                }
                                if let Some(i) = remove {
                                    self.attachments.remove(i);
                                }
                            });
                            ui.add_space(4.0);
                        }

                        // Enter sends immediately: take the Enter press out of the event
                        // queue before the multiline TextEdit sees it (so no newline is
                        // inserted), then send in this same frame. Shift+Enter still adds
                        // a line break.
                        let can_send = !self.show_settings
                            && !self.show_history
                            && self.pending_confirm.is_none();
                        let enter_pressed = can_send
                            && !self.busy
                            && ui.input_mut(|i| {
                                let plain_enter = |e: &egui::Event| {
                                    matches!(
                                        e,
                                        egui::Event::Key {
                                            key: egui::Key::Enter,
                                            pressed: true,
                                            modifiers,
                                            ..
                                        } if !modifiers.shift && !modifiers.ctrl && !modifiers.alt && !modifiers.command
                                    )
                                };
                                let pressed = i.events.iter().any(plain_enter);
                                if pressed {
                                    i.events.retain(|e| !plain_enter(e));
                                }
                                pressed
                            });
                        let resp = ui.add(
                            egui::TextEdit::multiline(&mut self.input)
                                .id(egui::Id::new(INPUT_ID))
                                .hint_text("Ask about anything on screen…")
                                .desired_rows(plan.composer_rows)
                                .desired_width(f32::INFINITY)
                                .frame(egui::Frame::NONE),
                        );
                        if self.focus_input {
                            resp.request_focus();
                            self.focus_input = false;
                        }
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                            if self.busy {
                                if design::button(ui, "Stop", ButtonVariant::Destructive).clicked()
                                {
                                    self.cancel_stream(ctx);
                                }
                                if !narrow_composer {
                                    design::muted(ui, "Streaming…");
                                }
                            } else if design::button(ui, "Send", ButtonVariant::Default).clicked()
                                || enter_pressed
                            {
                                self.send(ctx);
                            }
                            if design::button_sm(ui, "Screenshot", ButtonVariant::Outline)
                                .on_hover_text("Capture the window behind Saccade and attach it")
                                .clicked()
                            {
                                prompt_screenshot = true;
                            }
                            if design::button_sm(ui, "Attach", ButtonVariant::Ghost)
                                .on_hover_text("Attach an image file")
                                .clicked()
                            {
                                if let Some(path) = win::pick_image_file() {
                                    self.attach_file_path(&path);
                                }
                            }
                            if design::button_sm(ui, "Paste", ButtonVariant::Ghost)
                                .on_hover_text("Attach the image on the clipboard")
                                .clicked()
                            {
                                let img = arboard::Clipboard::new()
                                    .and_then(|mut c| c.get_image())
                                    .ok()
                                    .and_then(|d| {
                                        image::RgbaImage::from_raw(
                                            d.width as u32,
                                            d.height as u32,
                                            d.bytes.into_owned(),
                                        )
                                    });
                                match img {
                                    Some(rgba) => self.attach_capture(&rgba, "clipboard image"),
                                    None => {
                                        self.status = Some("No image on the clipboard.".into())
                                    }
                                }
                            }
                        });
                    });
                if plan.show_hints {
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        design::kbd(ui, "Enter");
                        design::muted(ui, "send");
                        design::kbd(ui, "Shift+Enter");
                        design::muted(ui, "new line");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            design::muted(ui, "Drop an image to attach");
                        });
                    });
                }
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(chrome_p.background)
                    .inner_margin(egui::Margin::symmetric(
                        if narrow_composer { 10 } else { 16 },
                        if narrow_composer { 8 } else { 12 },
                    )),
            )
            .show(root_ui, |ui| {
                crate::layout::conversation_column(ui, 820.0, |ui| {
                    if self.conv.messages.is_empty() {
                                ui.vertical_centered(|ui| {
                                    ui.add_space((ui.available_height() * 0.16).clamp(8.0, 64.0));
                                    ui.label(
                                        RichText::new("S")
                                            .font(design::semibold(26.0))
                                            .color(chrome_p.muted_foreground),
                                    );
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new("What can I help you with?")
                                            .font(design::semibold(19.0))
                                            .color(chrome_p.foreground),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "Ask about anything on your screen, attach an image, or use a shortcut below.",
                                            )
                                            .font(design::regular(12.5))
                                            .color(chrome_p.muted_foreground),
                                        )
                                        .wrap(),
                                    );
                                    if !narrow_composer {
                                        ui.add_space(12.0);
                                        for (label, shortcut) in [
                                            ("Open", &self.config.shortcuts.open),
                                            ("Screenshot", &self.config.shortcuts.screenshot),
                                            ("Solve this problem", &self.config.shortcuts.solve),
                                        ] {
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new(label)
                                                        .font(design::regular(11.5))
                                                        .color(chrome_p.muted_foreground),
                                                );
                                                design::kbd(ui, shortcut);
                                            });
                                        }
                                    }
                                });
                            } else {
                                let scroll = egui::ScrollArea::vertical()
                                    .auto_shrink([false, false])
                                    .stick_to_bottom(true);
                                scroll.show(ui, |ui| {
                                    // Re-read the length each step: a message action (Retry on
                                    // escalation retry, truncation retry) can truncate the tail this frame.
                                    let mut idx = 0;
                                    while idx < self.conv.messages.len() {
                                        self.message_ui(ui, idx);
                                        idx += 1;
                                    }
                                });
                            }
                });
            });

        // Confirmation for side-effecting tools (AlertDialog-style modal).
        if let Some(call) = self.pending_confirm.clone() {
            let summary = call_summary(&call.function.name, &call.function.arguments);
            let mut approve = false;
            let mut deny = false;
            let p = Palette::of(ctx);
            egui::Modal::new(egui::Id::unique("confirm-tool-action"))
                .frame(design::dialog_frame_for(ctx))
                .backdrop_color(if p.dark {
                    Color32::from_black_alpha(150)
                } else {
                    Color32::from_black_alpha(80)
                })
                .show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.label(
                        RichText::new("Allow this action?")
                            .font(design::semibold(16.0))
                            .color(p.foreground),
                    );
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new("The model wants to run this tool. Review the details before continuing.")
                                .font(design::regular(12.0))
                                .color(p.muted_foreground),
                        )
                        .wrap(),
                    );
                    ui.add_space(10.0);
                    design::muted_card(ui, |ui| {
                        ui.label(
                            RichText::new(format!("The model wants to run: {summary}"))
                                .font(design::semibold(12.5))
                                .color(p.foreground),
                        );
                        ui.add_space(3.0);
                        let shown: String = call.function.arguments.chars().take(600).collect();
                        ui.add(
                            egui::Label::new(
                                RichText::new(shown)
                                    .font(design::mono(11.0))
                                    .color(p.muted_foreground),
                            )
                            .wrap(),
                        );
                    });
                    ui.add_space(12.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if design::button(ui, "Allow once", ButtonVariant::Default).clicked() {
                            approve = true;
                        }
                        if design::button(ui, "Deny", ButtonVariant::Outline).clicked() {
                            deny = true;
                        }
                    });
                });
            if approve {
                self.approve_tool(ctx);
            } else if deny {
                self.deny_tool(ctx);
            }
        }

        if self.show_settings {
            self.settings_ui(ctx);
        }
        if self.show_history {
            self.history_ui(ctx);
        }
        self.image_viewer_ui(ctx);
        if prompt_screenshot {
            self.prompt_screenshot(ctx);
        }

        // Light repaint cadence only while a background tool is running.
        if self.awaiting_async_tool.is_some() {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }
}

/// Painted vector icons for the header, so the buttons never depend on an emoji
/// or symbol font being present on the machine.
#[derive(Clone, Copy)]
enum HeaderIcon {
    Plus,
    History,
    Restart,
    Settings,
    Close,
}

fn paint_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    icon: HeaderIcon,
    fg: Color32,
    _bg: Color32,
) {
    let c = rect.center();
    let stroke = egui::Stroke::new(1.7, fg);
    let r = 5.5;
    match icon {
        HeaderIcon::Plus => {
            painter.line_segment([egui::pos2(c.x - r, c.y), egui::pos2(c.x + r, c.y)], stroke);
            painter.line_segment([egui::pos2(c.x, c.y - r), egui::pos2(c.x, c.y + r)], stroke);
        }
        HeaderIcon::Close => {
            let d = 4.4;
            painter.line_segment([egui::pos2(c.x - d, c.y - d), egui::pos2(c.x + d, c.y + d)], stroke);
            painter.line_segment([egui::pos2(c.x + d, c.y - d), egui::pos2(c.x - d, c.y + d)], stroke);
        }
        HeaderIcon::History => {
            painter.circle_stroke(c, 5.6, stroke);
            painter.line_segment([c, egui::pos2(c.x, c.y - 3.6)], stroke);
            painter.line_segment([c, egui::pos2(c.x + 2.6, c.y + 0.9)], stroke);
        }
        HeaderIcon::Restart => {
            // Circular arrow: ~300° arc with an arrowhead at the open end.
            let radius = 5.6f32;
            let mut pts: Vec<egui::Pos2> = Vec::new();
            let steps = 20;
            for k in 0..=steps {
                let a = (-60.0 + 300.0 * (k as f32 / steps as f32)).to_radians();
                pts.push(egui::pos2(c.x + radius * a.cos(), c.y + radius * a.sin()));
            }
            let end = *pts.last().unwrap();
            painter.add(egui::Shape::line(pts, stroke));
            let tip = egui::pos2(end.x, end.y);
            painter.line_segment([tip, egui::pos2(tip.x + 3.4, tip.y - 1.2)], stroke);
            painter.line_segment([tip, egui::pos2(tip.x + 0.6, tip.y - 3.6)], stroke);
        }
        HeaderIcon::Settings => {
            // A proper cog: an open ring with eight radial teeth.
            let ring_r = 3.5f32;
            let tooth_outer = 6.5f32;
            let cog_stroke = egui::Stroke::new(1.8, fg);
            painter.circle_stroke(c, ring_r, cog_stroke);
            for k in 0..8 {
                let a = k as f32 * std::f32::consts::TAU / 8.0;
                let (sin, cos) = a.sin_cos();
                painter.line_segment(
                    [
                        egui::pos2(c.x + ring_r * cos, c.y + ring_r * sin),
                        egui::pos2(c.x + tooth_outer * cos, c.y + tooth_outer * sin),
                    ],
                    cog_stroke,
                );
            }
        }
    }
}

/// The brand mark: a vector eye in a rounded tile (see [`crate::brand`]).
fn header_mark(ui: &mut egui::Ui, size: f32) {
    let p = Palette::of(ui.ctx());
    let (mark_rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    crate::brand::paint_mark(ui.painter(), mark_rect, p.primary, p.primary_foreground);
}

fn header_button(
    ui: &mut egui::Ui,
    icon: HeaderIcon,
    label: Option<&str>,
    tip: &str,
) -> bool {
    let p = Palette::of(ui.ctx());
    let width = if label.is_some() { 70.0 } else { 30.0 };
    let height = 30.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let resp = resp.on_hover_text(tip);
    let hovered = resp.hovered();
    let pressed = resp.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = if pressed {
        p.accent_hover
    } else if hovered {
        p.accent
    } else {
        Color32::TRANSPARENT
    };
    let fg = if hovered || pressed {
        p.accent_foreground
    } else {
        p.muted_foreground
    };
    let radius = egui::CornerRadius::same(design::RADIUS_MD);
    let painter = ui.painter();
    if bg.a() > 0 {
        painter.rect_filled(rect, radius, bg);
    }
    let icon_rect = if let Some(text) = label {
        painter.text(
            egui::pos2(rect.left() + 31.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            text,
            design::regular(12.5),
            fg,
        );
        egui::Rect::from_min_max(
            egui::pos2(rect.left() + 7.0, rect.top()),
            egui::pos2(rect.left() + 25.0, rect.bottom()),
        )
    } else {
        rect
    };
    paint_icon(painter, icon_rect, icon, fg, if bg.a() > 0 { bg } else { p.card });
    resp.clicked()
}
