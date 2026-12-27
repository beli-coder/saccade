//! Windows UI layer: an eframe/egui window driven by platform events
//! (global hotkeys, tray, region selector, selected text) and streaming
//! responses from the local OpenAI-compatible backend.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use eframe::egui;
use egui::{Color32, RichText};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use serde_json::Value;

use crate::attachments;
use crate::chat::{ChatMessage, Conversation, ImageAttachment, Role, ToolCall};
use crate::config::{self, Config, ScreenshotFormat, ThemeMode};
use crate::logging;
use crate::math;
use crate::platform::{HotkeyKind, PlatformEvent};
use crate::platform::win;
use crate::provider::{ChatParams, Provider, ProviderEvent, build_api_messages, build_payload};
use crate::secrets;
use crate::store::ConversationStore;
use crate::tools::{self, ToolContext};

/// Key under which the optional local-endpoint bearer token is stored.
pub const API_KEY_SECRET: &str = "backend_api_key";
const INPUT_ID: &str = "saccade-input";
const MAX_TOOL_ROUNDS: usize = 4;
const MAX_ATTACHMENTS: usize = 4;

enum UiEvent {
    Platform(PlatformEvent),
    Provider(ProviderEvent),
    ToolDone {
        id: String,
        result: Result<String, String>,
    },
}

pub fn run() -> eframe::Result {
    let config_path = config::config_path();
    let (config, warn) = Config::load(&config_path);
    logging::init(
        config::log_dir(),
        config.logging.enabled,
        config.logging.max_bytes,
    );

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(crate::APP_NAME)
            .with_app_id("saccade")
            .with_inner_size([config.ui.width, config.ui.max_height.min(900.0)])
            .with_min_inner_size([320.0, 240.0])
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
            )))
        }),
    )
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
    status: Option<String>,
    error: Option<String>,
    show_settings: bool,
    settings_draft: Option<Config>,
    api_key_draft: String,
    show_history: bool,
    md_cache: CommonMarkCache,
    queued_tools: VecDeque<ToolCall>,
    pending_confirm: Option<ToolCall>,
    awaiting_async_tool: Option<ToolCall>,
    tool_round: usize,
    prev_window: Option<isize>,
    quitting: bool,
}

fn apply_theme(ctx: &egui::Context, theme: ThemeMode) {
    match theme {
        ThemeMode::Dark => ctx.set_theme(egui::ThemePreference::Dark),
        ThemeMode::Light => ctx.set_theme(egui::ThemePreference::Light),
        ThemeMode::System => ctx.set_theme(egui::ThemePreference::System),
    }
}

impl SaccadeApp {
    fn new(ctx: &egui::Context, config: Config, warn: Option<String>) -> Self {
        let config_path = config::config_path();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (tx, rx) = channel::<UiEvent>();

        // Global hotkeys + tray live on a dedicated Win32 message thread.
        let mut shortcuts = Vec::new();
        for (kind, text) in [
            (HotkeyKind::Open, &config.shortcuts.open),
            (HotkeyKind::Screenshot, &config.shortcuts.screenshot),
            (HotkeyKind::Region, &config.shortcuts.region),
            (HotkeyKind::SelectText, &config.shortcuts.selection),
        ] {
            match crate::shortcuts::parse_shortcut(text) {
                Ok(sc) => shortcuts.push((kind, sc)),
                Err(e) => eprintln!("shortcut {text}: {e}"),
            }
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
        let mut cfg = config;
        cfg.backend.api_key = api_key.clone();
        apply_theme(ctx, cfg.ui.theme);

        let mut status = None;
        if let Some(w) = warn {
            status = Some(w);
        }
        if let Err(e) = platform_result {
            status = Some(format!("Hotkeys/tray unavailable: {e}"));
        }

        let mut app = Self {
            config: cfg,
            config_path,
            store,
            conv: Conversation::new(),
            rt,
            tx,
            rx,
            visible: true,
            input: String::new(),
            attachments: Vec::new(),
            focus_input: true,
            busy: false,
            stream_msg: None,
            stream_abort: None,
            status,
            error: None,
            show_settings: false,
            settings_draft: None,
            api_key_draft: api_key.unwrap_or_default(),
            show_history: false,
            md_cache: CommonMarkCache::default(),
            queued_tools: VecDeque::new(),
            pending_confirm: None,
            awaiting_async_tool: None,
            tool_round: 0,
            prev_window: None,
            quitting: false,
        };
        // A fresh conversation is restored only if the user asks (History).
        app.status = app.status.take();
        app
    }

    // ----------------------------------------------------------------- event pump

    fn poll_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiEvent::Platform(pe) => self.handle_platform(pe, ctx),
                UiEvent::Provider(pe) => self.handle_provider(pe, ctx),
                UiEvent::ToolDone { id, result } => {
                    self.awaiting_async_tool = None;
                    self.finish_tool(id, result, ctx);
                }
            }
        }
    }

    fn handle_platform(&mut self, ev: PlatformEvent, ctx: &egui::Context) {
        match ev {
            PlatformEvent::Hotkey(h) => {
                match h.kind {
                    HotkeyKind::Open => {
                        self.prev_window = Some(h.prev_hwnd);
                        self.show_window(ctx);
                    }
                    HotkeyKind::Screenshot => {
                        self.prev_window = Some(h.prev_hwnd);
                        self.attach_window_capture(h.prev_hwnd, h.prev_app.as_deref());
                        self.show_window(ctx);
                    }
                    HotkeyKind::Region => {
                        self.hide_window(ctx);
                        win::spawn_region_selector();
                    }
                    HotkeyKind::SelectText => {
                        match win::capture_selected_text() {
                            Some(text) => {
                                if !self.input.is_empty() {
                                    self.input.push(' ');
                                }
                                self.input.push_str(text.trim());
                                self.show_window(ctx);
                            }
                            None => {
                                self.show_window(ctx);
                                self.status = Some("No selected text found in the foreground window.".into());
                            }
                        }
                    }
                }
            }
            PlatformEvent::RegionResult(cap) => {
                if let Some(cap) = cap {
                    self.attach_capture(&cap.image, &cap.label);
                }
                self.show_window(ctx);
            }
            PlatformEvent::SelectedText(text) => {
                if let Some(t) = text {
                    if !self.input.is_empty() {
                        self.input.push(' ');
                    }
                    self.input.push_str(t.trim());
                }
                self.show_window(ctx);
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

    fn handle_provider(&mut self, ev: ProviderEvent, ctx: &egui::Context) {
        match ev {
            ProviderEvent::Delta { content, reasoning } => {
                if self.stream_msg.is_none() {
                    let idx = self.conv.push(ChatMessage::assistant(""));
                    self.stream_msg = Some(idx);
                }
                if let Some(idx) = self.stream_msg {
                    if let Some(m) = self.conv.messages.get_mut(idx) {
                        m.content.push_str(&content);
                        if !reasoning.is_empty() {
                            let r = m.reasoning.get_or_insert_with(String::new);
                            r.push_str(&reasoning);
                        }
                    }
                }
            }
            ProviderEvent::Finished {
                finish_reason,
                tool_calls,
                prompt_tokens,
                completion_tokens,
            } => {
                let idx = self.stream_msg.take();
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
                    self.status = Some(format!(
                        "{} · prompt {p} tok · answer {c} tok",
                        finish_reason.clone().unwrap_or_else(|| "done".into())
                    ));
                } else {
                    self.status = finish_reason.clone();
                }
                if tool_calls.is_empty() || !self.config.tools.enabled {
                    self.finish_turn();
                } else {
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

    // ----------------------------------------------------------------- window

    fn show_window(&mut self, ctx: &egui::Context) {
        self.visible = true;
        self.focus_input = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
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
            Some(label.to_string()),
        ) {
            Ok(att) => {
                self.status = Some(format!(
                    "Attached {} ({}×{})",
                    if label.is_empty() { "screen capture" } else { label },
                    att.width,
                    att.height
                ));
                self.attachments.push(att);
                self.focus_input = true;
            }
            Err(e) => self.error = Some(format!("Capture could not be encoded: {e}")),
        }
    }

    fn attach_window_capture(&mut self, hwnd: isize, app: Option<&str>) {
        match win::capture_window(hwnd) {
            Some(cap) => {
                let label = match (app, cap.label.is_empty()) {
                    (Some(a), true) => a.to_string(),
                    (Some(a), false) => format!("{a} — {}", cap.label),
                    (None, _) => cap.label,
                };
                self.attach_capture(&cap.image, &label);
            }
            None => {
                self.status = Some("The foreground window could not be captured.".into());
            }
        }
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
        match attachments::encode_file(path, s.format, s.jpeg_quality, s.max_edge, Some(name.clone())) {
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
        self.input.clear();
        self.error = None;
        self.tool_round = 0;
        self.queued_tools.clear();
        self.pending_confirm = None;
        self.awaiting_async_tool = None;
        self.conv.push_user(&text, images);
        self.busy = true;
        self.start_request(ctx);
    }

    fn start_request(&mut self, ctx: &egui::Context) {
        self.error = None;
        let api_key = secrets::get(API_KEY_SECRET);
        let provider = match Provider::new(&self.config.backend.base_url, api_key) {
            Ok(p) => p,
            Err(e) => {
                self.busy = false;
                self.error = Some(e);
                return;
            }
        };
        let b = &self.config.backend;
        let params = ChatParams {
            model: b.model.clone(),
            temperature: b.temperature,
            max_tokens: b.max_tokens,
            reasoning_param: b.reasoning_param.clone(),
            reasoning_on_value: b.reasoning_on_value.clone(),
            reasoning: b.reasoning,
            tools: self.config.tools.enabled,
        };
        let mut system_prompt = self.config.system_prompt.clone();
        system_prompt.push_str(crate::research::prompt_addendum(self.config.research.mode));
        let api_messages = build_api_messages(&system_prompt, &self.conv.messages);
        let tool_specs = if self.config.tools.enabled {
            let mut specs = tools::specs();
            if self.config.research.mode != config::SearchMode::Offline {
                specs.extend(crate::research::specs());
            }
            Some(specs)
        } else {
            None
        };
        let payload = build_payload(&params, api_messages, tool_specs.as_deref());

        // Placeholder for the streaming answer (added after the payload is built so
        // the empty message is never sent to the backend).
        let idx = self.conv.push(ChatMessage::assistant(""));
        self.stream_msg = Some(idx);
        self.busy = true;
        self.status = Some("Thinking…".into());

        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        let handle = self.rt.spawn(async move {
            provider
                .stream_chat(&payload, |ev| {
                    let _ = tx.send(UiEvent::Provider(ev));
                    ctx2.request_repaint();
                })
                .await;
        });
        self.stream_abort = Some(handle.abort_handle());
    }

    fn cancel_stream(&mut self, ctx: &egui::Context) {
        if let Some(h) = self.stream_abort.take() {
            h.abort();
        }
        if self.stream_msg.take().is_some() {
            if let Some(last) = self.conv.messages.last() {
                if last.role == Role::Assistant
                    && last.content.trim().is_empty()
                    && last.tool_calls.is_empty()
                {
                    self.conv.messages.pop();
                }
            }
        }
        self.busy = false;
        self.status = Some("Stopped.".into());
        self.save_conversation();
        ctx.request_repaint();
    }

    fn finish_turn(&mut self) {
        self.busy = false;
        self.stream_abort = None;
        self.save_conversation();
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

    fn process_tools(&mut self, ctx: &egui::Context) {
        loop {
            if self.awaiting_async_tool.is_some() || self.pending_confirm.is_some() {
                return;
            }
            let Some(call) = self.queued_tools.pop_front() else {
                if self.tool_round < MAX_TOOL_ROUNDS {
                    self.start_request(ctx);
                } else {
                    self.status = Some(format!("Stopped after {MAX_TOOL_ROUNDS} tool rounds."));
                    self.finish_turn();
                }
                return;
            };
            if tools::requires_confirmation(&call.function.name) {
                self.pending_confirm = Some(call);
                return;
            }
            self.run_tool(call, ctx);
        }
    }

    fn run_tool(&mut self, call: ToolCall, ctx: &egui::Context) {
        let name = call.function.name.clone();
        let args = call.function.arguments.clone();
        if crate::research::is_research_tool(&name) {
            self.spawn_research_tool(call, ctx);
            return;
        }
        let result = tools::execute(&self.tool_ctx(), &name, &args);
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
        self.rt.spawn(async move {
            let result = crate::research::execute(cfg, &name, &args).await;
            let _ = tx.send(UiEvent::ToolDone { id, result });
            ctx2.request_repaint();
        });
    }

    fn finish_tool(
        &mut self,
        id: String,
        result: Result<String, String>,
        ctx: &egui::Context,
    ) {
        let content = match result {
            Ok(text) => text,
            Err(e) => format!("Tool error: {e}"),
        };
        self.conv.push(ChatMessage::tool(id, content));
        self.process_tools(ctx);
    }

    fn approve_tool(&mut self, ctx: &egui::Context) {
        if let Some(call) = self.pending_confirm.take() {
            self.run_tool(call, ctx);
        }
    }

    fn deny_tool(&mut self, ctx: &egui::Context) {
        if let Some(call) = self.pending_confirm.take() {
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
        self.show_settings = true;
    }

    fn apply_settings(&mut self, ctx: &egui::Context) {
        let Some(draft) = self.settings_draft.take() else {
            return;
        };
        let errs = draft.validate();
        if !errs.is_empty() {
            self.error = Some(errs.join("; "));
            self.settings_draft = Some(draft);
            return;
        }
        // API key: in DPAPI-protected secrets.dat, never in config.toml.
        let key = self.api_key_draft.trim().to_string();
        let secret_result = secrets::set(
            API_KEY_SECRET,
            if key.is_empty() { None } else { Some(key.as_str()) },
        );
        let mut new_cfg = draft.clone();
        new_cfg.backend.api_key = if key.is_empty() { None } else { Some(key) };
        match new_cfg.save(&self.config_path) {
            Ok(()) => {
                apply_theme(ctx, new_cfg.ui.theme);
                self.store = ConversationStore::new(config::conversations_dir())
                    .with_ephemeral(new_cfg.history.ephemeral)
                    .with_retention_days(new_cfg.history.retention_days);
                self.config = new_cfg;
                self.show_settings = false;
                self.error = None;
                self.status = Some(match secret_result {
                    Ok(()) => "Settings saved. Shortcut changes apply after a restart.".into(),
                    Err(e) => format!("Settings saved, but the API key could not be stored: {e}"),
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
        self.queued_tools.clear();
        self.pending_confirm = None;
        self.awaiting_async_tool = None;
        self.input.clear();
        self.attachments.clear();
        self.error = None;
        self.status = None;
        self.focus_input = true;
    }

    // ----------------------------------------------------------------- settings UI

    fn settings_ui(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut save_clicked = false;
        let mut cancel_clicked = false;
        let draft = self.settings_draft.as_mut();
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| {
                let Some(d) = draft else { return };
                egui::ScrollArea::vertical().max_height(560.0).show(ui, |ui| {
                    ui.collapsing("Model backend (local only)", |ui| {
                        ui.label("Base URL (must be localhost / 127.0.0.1 / ::1)");
                        ui.text_edit_singleline(&mut d.backend.base_url);
                        ui.label("Model");
                        ui.text_edit_singleline(&mut d.backend.model);
                        ui.label("API key (optional; stored encrypted with Windows DPAPI, never in config.toml)");
                        ui.add(egui::TextEdit::singleline(&mut self.api_key_draft).password(true));
                        ui.horizontal(|ui| {
                            ui.label("Context tokens");
                            ui.add(egui::DragValue::new(&mut d.backend.context_tokens).range(512..=1_000_000));
                            ui.label("Max answer tokens");
                            ui.add(egui::DragValue::new(&mut d.backend.max_tokens).range(1..=32768));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Temperature");
                            ui.add(egui::DragValue::new(&mut d.backend.temperature).range(0.0..=2.0).speed(0.05));
                            ui.checkbox(&mut d.backend.reasoning, "Reasoning toggle");
                        });
                        ui.label("Reasoning parameter / on-value");
                        ui.horizontal(|ui| {
                            ui.text_edit_singleline(&mut d.backend.reasoning_param);
                            ui.text_edit_singleline(&mut d.backend.reasoning_on_value);
                        });
                    });

                    ui.collapsing("Tools", |ui| {
                        ui.checkbox(&mut d.tools.enabled, "Allow the model to call local tools");
                        ui.label("Calculator and SymPy run without confirmation; every other tool asks first.");
                        ui.label("Python interpreter for SymPy (empty = auto-detect)");
                        ui.text_edit_singleline(&mut d.tools.python_path);
                        ui.horizontal(|ui| {
                            ui.label("SymPy timeout (s)");
                            ui.add(egui::DragValue::new(&mut d.tools.sympy_timeout_s).range(3..=120));
                        });
                    });

                    ui.collapsing("Web research (free, no keys)", |ui| {
                        ui.label("Mode");
                        egui::ComboBox::from_id_salt("research-mode")
                            .selected_text(d.research.mode.label())
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut d.research.mode, config::SearchMode::Offline, "Offline — no network tools");
                                ui.selectable_value(&mut d.research.mode, config::SearchMode::Automatic, "Automatic — model decides");
                                ui.selectable_value(&mut d.research.mode, config::SearchMode::Research, "Research — cite sources");
                            });
                        ui.label("SearXNG base URL for web_search (empty = off; e.g. http://localhost:8888)");
                        ui.text_edit_singleline(&mut d.research.searxng_url);
                        ui.label("Contact for User-Agent (optional email/URL, requested by scholarly APIs)");
                        ui.text_edit_singleline(&mut d.research.user_agent_contact);
                        ui.horizontal(|ui| {
                            ui.label("Results per search");
                            ui.add(egui::DragValue::new(&mut d.research.max_results).range(1..=10));
                            ui.label("Max chars per source");
                            ui.add(egui::DragValue::new(&mut d.research.max_chars_per_source).range(500..=24000));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Timeout (s)");
                            ui.add(egui::DragValue::new(&mut d.research.request_timeout_s).range(5..=60));
                            ui.label("Min spacing (ms)");
                            ui.add(egui::DragValue::new(&mut d.research.min_interval_ms).range(250..=5000));
                        });
                        ui.label("Direct public APIs: Wikipedia, Wikidata, arXiv, Crossref, PubMed, webpage reader.");
                    });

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
                        ui.horizontal(|ui| {
                            ui.label("Width");
                            ui.add(egui::DragValue::new(&mut d.ui.width).range(320.0..=1600.0));
                            ui.label("Max height");
                            ui.add(egui::DragValue::new(&mut d.ui.max_height).range(240.0..=2000.0));
                        });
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
                        ui.horizontal(|ui| {
                            ui.label("JPEG quality");
                            ui.add(egui::DragValue::new(&mut d.screenshot.jpeg_quality).range(1..=100));
                            ui.label("Max edge (px)");
                            ui.add(egui::DragValue::new(&mut d.screenshot.max_edge).range(200..=8000));
                        });
                        ui.checkbox(&mut d.screenshot.include_window_metadata, "Include window name in attachment label");
                    });

                    ui.collapsing("History and privacy", |ui| {
                        ui.checkbox(&mut d.history.enabled, "Save conversations on this machine");
                        ui.checkbox(&mut d.history.ephemeral, "Ephemeral mode (never write conversations to disk)");
                        ui.horizontal(|ui| {
                            ui.label("Keep for (days)");
                            ui.add(egui::DragValue::new(&mut d.history.retention_days).range(1..=3650));
                        });
                        ui.checkbox(&mut d.logging.enabled, "Diagnostic log (no conversation content)");
                    });

                    ui.collapsing("Global shortcuts (restart to apply)", |ui| {
                        ui.label("Open");
                        ui.text_edit_singleline(&mut d.shortcuts.open);
                        ui.label("Open with active-window screenshot");
                        ui.text_edit_singleline(&mut d.shortcuts.screenshot);
                        ui.label("Capture region");
                        ui.text_edit_singleline(&mut d.shortcuts.region);
                        ui.label("Capture selected text");
                        ui.text_edit_singleline(&mut d.shortcuts.selection);
                    });

                    ui.collapsing("System prompt", |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut d.system_prompt)
                                .desired_rows(6)
                                .desired_width(f32::INFINITY),
                        );
                    });
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        save_clicked = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel_clicked = true;
                    }
                });
            });
        self.show_settings = open;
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
        let mut load_id: Option<String> = None;
        let mut delete_id: Option<String> = None;
        let mut clear_all = false;
        let metas = self.store.list();
        egui::Window::new("History")
            .open(&mut open)
            .default_width(420.0)
            .show(ctx, |ui| {
                if metas.is_empty() {
                    ui.label("No saved conversations.");
                    return;
                }
                egui::ScrollArea::vertical().max_height(400.0).show(ui, |ui| {
                    for m in &metas {
                        ui.horizontal(|ui| {
                            let label = format!("{} — {} ({} msgs)", m.title, m.updated_at, m.message_count);
                            if ui.small_button(label).on_hover_text("Open").clicked() {
                                load_id = Some(m.id.clone());
                            }
                            if ui.small_button("🗑").on_hover_text("Delete").clicked() {
                                delete_id = Some(m.id.clone());
                            }
                        });
                    }
                });
                ui.separator();
                if ui.button("Clear all history").clicked() {
                    clear_all = true;
                }
            });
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
                self.error = None;
                self.status = None;
                ctx.request_repaint();
            }
        }
    }

    // ----------------------------------------------------------------- messages UI

    fn message_ui(&mut self, ui: &mut egui::Ui, idx: usize) {
        let msg = &self.conv.messages[idx];
        match msg.role {
            Role::User => {
                ui.label(RichText::new("You").strong().small());
                if !msg.images.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        for im in &msg.images {
                            let label = im
                                .label
                                .clone()
                                .unwrap_or_else(|| format!("image {}×{}", im.width, im.height));
                            ui.label(RichText::new(format!("🖼 {label}")).small().weak());
                        }
                    });
                }
                if !msg.content.is_empty() {
                    ui.add(egui::Label::new(msg.content.as_str()).wrap());
                }
                ui.separator();
            }
            Role::Assistant => {
                ui.label(RichText::new("Assistant").strong().small());
                if let Some(r) = &msg.reasoning {
                    if !r.trim().is_empty() && msg.content.trim().is_empty() {
                        ui.collapsing("Reasoning", |ui| {
                            ui.add(egui::Label::new(RichText::new(r.as_str()).weak()).wrap());
                        });
                    }
                }
                if !msg.content.trim().is_empty() {
                    render_markdown(ui, &mut self.md_cache, &msg.content);
                } else if msg.tool_calls.is_empty() && self.busy {
                    ui.label(RichText::new("…").weak());
                }
                for call in &msg.tool_calls {
                    let summary = call_summary(&call.function.name, &call.function.arguments);
                    ui.label(RichText::new(format!("⚙ {summary}")).small().weak());
                }
                if !msg.content.is_empty() {
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(msg.content.clone());
                    }
                }
                ui.separator();
            }
            Role::Tool => {
                let content = msg.content.clone();
                egui::CollapsingHeader::new("Tool result")
                    .id_salt(("tool", idx))
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(content.as_str()).monospace()).wrap());
                    });
                ui.separator();
            }
            Role::System => {
                ui.label(RichText::new(msg.content.as_str()).weak().small());
            }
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

fn render_math(ui: &mut egui::Ui, latex: &str, display: bool) {
    let text = math::latex_to_text(latex);
    if display {
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(text).monospace());
        });
    } else {
        ui.label(RichText::new(text).monospace());
    }
}

fn render_markdown(ui: &mut egui::Ui, cache: &mut CommonMarkCache, text: &str) {
    let math_fn: &egui_commonmark::RenderMathFn = &render_math;
    CommonMarkViewer::new()
        .render_math_fn(Some(math_fn))
        .show(ui, cache, text);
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

        egui::Panel::top("header").show(root_ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Saccade").strong());
                let mut mode = self.config.research.mode;
                egui::ComboBox::from_id_salt("quick-mode")
                    .width(92.0)
                    .selected_text(mode.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut mode, config::SearchMode::Offline, "Offline");
                        ui.selectable_value(&mut mode, config::SearchMode::Automatic, "Automatic");
                        ui.selectable_value(&mut mode, config::SearchMode::Research, "Research");
                    });
                if mode != self.config.research.mode {
                    self.config.research.mode = mode;
                    if let Err(e) = self.config.save(&self.config_path) {
                        self.error = Some(format!("mode not saved: {e}"));
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("✕").on_hover_text("Hide (Esc)").clicked() {
                        self.dismiss(ctx);
                    }
                    if ui.button("⚙").on_hover_text("Settings").clicked() {
                        self.open_settings();
                    }
                    if ui.button("🕘").on_hover_text("History").clicked() {
                        self.show_history = !self.show_history;
                    }
                    if ui.button("＋ New").on_hover_text("New conversation").clicked() {
                        self.new_conversation(ctx);
                    }
                });
            });
            if let Some(err) = self.error.clone() {
                ui.label(RichText::new(err).color(Color32::from_rgb(240, 120, 100)));
            }
            if let Some(st) = self.status.clone() {
                ui.label(RichText::new(st).small().weak());
            }
        });

        egui::Panel::bottom("composer").show(root_ui, |ui| {
            // Attachment chips (indicator before anything is sent).
            if !self.attachments.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    let mut remove: Option<usize> = None;
                    for (i, att) in self.attachments.iter().enumerate() {
                        let label = att
                            .label
                            .clone()
                            .unwrap_or_else(|| format!("image {}×{}", att.width, att.height));
                        if ui
                            .small_button(format!("🖼 {label} ✕"))
                            .on_hover_text("Remove attachment")
                            .clicked()
                        {
                            remove = Some(i);
                        }
                    }
                    if let Some(i) = remove {
                        self.attachments.remove(i);
                    }
                });
            }
            ui.add(egui::Label::new(self.input.as_str()).wrap()); // no-op sizing hint
            let resp = ui.add(
                egui::TextEdit::multiline(&mut self.input)
                    .id(egui::Id::new(INPUT_ID))
                    .hint_text("Ask about anything on screen… (Enter to send)")
                    .desired_rows(2)
                    .desired_width(f32::INFINITY),
            );
            if self.focus_input {
                resp.request_focus();
                self.focus_input = false;
            }
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if self.busy {
                    if ui.button("Stop").clicked() {
                        self.cancel_stream(ctx);
                    }
                    ui.label(RichText::new("Streaming…").small().weak());
                } else if ui.button("Send").clicked() || enter {
                    self.send(ctx);
                }
                if ui.button("Paste image").on_hover_text("Attach the image on the clipboard").clicked() {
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
                        None => self.status = Some("No image on the clipboard.".into()),
                    }
                }
                if ui.button("Attach image…").clicked() {
                    if let Some(path) = win::pick_image_file() {
                        self.attach_file_path(&path);
                    }
                }
            });
        });

        egui::CentralPanel::default().show(root_ui, |ui| {
            let scroll = egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true);
            scroll.show(ui, |ui| {
                for idx in 0..self.conv.messages.len() {
                    self.message_ui(ui, idx);
                }
            });
        });

        // Confirmation for side-effecting tools.
        if let Some(call) = self.pending_confirm.clone() {
            let summary = call_summary(&call.function.name, &call.function.arguments);
            let mut approve = false;
            let mut deny = false;
            egui::Window::new("Allow this action?")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(RichText::new(format!("The model wants to run:{summary}")).strong());
                    let shown: String = call.function.arguments.chars().take(600).collect();
                    ui.add(egui::Label::new(RichText::new(shown).monospace().small()).wrap());
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Allow once").clicked() {
                            approve = true;
                        }
                        if ui.button("Deny").clicked() {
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

        // Light repaint cadence only while a background tool is running.
        if self.awaiting_async_tool.is_some() {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }
}
