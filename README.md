# Saccade

**Press a key. Glance. Ask. Move on.**

> A *saccade* is the rapid eye movement that lands your gaze on what you want to see.
> Saccade is the desktop equivalent: a native, local-first, screen-aware AI assistant for Windows that appears instantly, answers the question about whatever is in front of you, and gets out of the way.

Saccade is a single, small Rust executable that lives quietly in memory and wakes on a keyboard shortcut. It is not a chatbot app, not an Electron shell, and not an AI workspace. It is meant to feel like a feature of the operating system.

## Status

**Pre-alpha.** The specification is in [`docs/DESIGN.md`](docs/DESIGN.md).

The source tree now contains the full application: the Windows UI (`src/app.rs`, egui/eframe 0.38), Win32 platform layer (`src/platform/win.rs`: global hotkeys, tray, window/monitor/region capture, clipboard text, DPAPI), the local OpenAI-compatible streaming client (`src/provider.rs`), conversation store, config, markdown/math rendering, and the local tool set. Unit tests (`cargo test --lib`) pass on the development host; the Windows target type-checks with `cargo check --target x86_64-pc-windows-gnu` and has not yet been run on Windows hardware. Notes and screenshots are captured only on explicit hotkeys, and the backend URL must be loopback.

## Get the binary

A pre-alpha `saccade.exe` (Windows x64, 25.2 MB including the embedded Python+SymPy bundle, no installer, no dependencies to install) is attached to the latest [GitHub Release](../../releases). Download it, put it in a folder of your choice, and run it.

What to expect on first launch:
- A window appears; the prompt box is focused. Escape hides it, and closing the window hides it to the tray instead of quitting.
- Chat needs an OpenAI-compatible backend. The default is `http://127.0.0.1:52625/v1` (FastFlowLM). The endpoint and model are editable in Settings; until a backend answers, the app shows the connection error.
- Units 2–4 of the build: the API key (if the backend wants one) is stored with Windows DPAPI in `secrets.dat` beside the config, never in logs.
- Nothing leaves your machine unless you switch web research on.

## Build from source

Requires Rust (edition 2024, rustc 1.95+) and, for the cross-build, `x86_64-w64-mingw32-gcc`.

```sh
# native Windows build
cargo build --release
# from a Linux host to Windows
cargo build --release --target x86_64-pc-windows-gnu
```

Output: `target/release/saccade.exe` (or `target/x86_64-pc-windows-gnu/release/saccade.exe`).

```sh
SACCADE_TEST_PYTHON=/path/to/sympy-venv/bin/python cargo test --lib   # 334 unit tests
cargo run --example research_probe -- --suite                        # live provider probe
```

## Headless benchmark runner (`--bench`)

`saccade --bench <input.jsonl> --out <results.jsonl>` runs benchmark cases without a window, tray or hotkeys. It uses the same portable harness the GUI uses: system-prompt construction, tool-tier selection/serialization, `thinking_request` + `effective_temperature`, `RequestTemplate` / `messages_to_api`, `Provider` / `EscalationClient` SSE parsing, plaintext tool-call recovery, routing meta-tool interception, the tool-round budget and the same rotating log file. Pressing `--bench` returns an exit code: `0` when all cases finish (per-case `expect` failures are telemetry, not process failures), non-zero on bad arguments, input parsing/config loading failure or output write failure.

```sh
# Windows (recommended: --out works even without an attached console)
saccade.exe --bench prompts.jsonl --out results.jsonl

# Explicit flags
saccade.exe --bench prompts.jsonl --out results.jsonl ^
  --force-role primary --think false --repeat 3 --cooldown-ms 500 --dry-run-tools
```

Flags: `--bench <input.jsonl>` (alias `--batch`), `--out <output.jsonl>` (default stdout), `--force-role primary|escalation|gate` (default `primary`, bypassing the decision gate; `gate` runs the configured gate and follows it), `--think true|false` (default for cases without a `think` field; a case's own `think` wins), `--repeat <N>` (default 1, `run_index` is 0-based), `--cooldown-ms <ms>` (sleep between runs, default 0), `--dry-run-tools` (always on in bench mode), `--meta-out <run_meta.json>` (version, git SHA, config SHA-256 + redacted config snapshot, CLI args, tool-round cap, plaintext fallback flag and decision config), `--capture-raw-sse` with `--sse-dir <dir>` (one JSON line per raw event in `<sse-dir>/run_<run_idx>_<id>.jsonl`, linked by `raw_sse_path`/`raw_sse_event_count`; `--sse-dir` implies capture, `--capture-raw-sse` without it is a bad-argument error) and `--fixtures-dir <dir>` (resolve relative `images` paths).

Each input JSONL line is one case: `{"prompt": "..."}` is the minimal case; the full shape is:

```json
{"id":"tool_capture_01","category":"tool_call","prompt":"help me with this email i'm writing on my screen","think":false,"tool_tier":"full","images":[],"max_rounds":3,"messages":[],"mock_tool_results":{"capture_screen":"mock screen result"},"expect":{"tool_names":["capture_screen"],"forbid_plaintext_tool":true}}
```

`tool_tier` is `none|basic|full`; `messages` is pre-seeded `ChatMessage` history; `images` are local paths encoded with the existing attachment encoder; `max_rounds` is clamped to `tools.max_tool_rounds`. Optional `concurrency_group` runs different groups concurrently while preserving order within a group (ungrouped cases share one sequential group), and `delay_ms` sleeps before that case's run. Unknown suite metadata fields are ignored, so enriched JSONL lines pass through unchanged. Tool calls are never executed in bench mode: `mock_tool_results[tool_name]` is returned when configured, otherwise a deterministic `[dry-run] <name> ...` result is fed back for multi-round loops. `expect.tool_names` lists tools that must be called; `expect.forbid_plaintext_tool: true` fails the case when `name{...}` / `<|"|>` plaintext tool syntax appears in streamed content (even if the fallback parser recovered it). A request/setup/loop error always fails `expect_pass`.

One JSONL telemetry object is written per run (v3 schema; all v2 keys kept): `id`, `category`, `run_index`, `repeat_idx` (alias), `timestamp`; `role`, `model`, `response_model`, `model_match`; `think`, `temperature_sent`, `tool_tier`, `tools_sent_count`, `tool_names_sent`; `ttft_ms`, `total_ms`, `prefill_duration_s`, `decoding_duration_s`, `prefill_tps`, `decoding_tps`; `prompt_tokens`, `cached_tokens`, `completion_tokens`, `active_kv_tokens`, `finish_reason`; `structured_tool_calls` (`name`, `arguments_valid_json`, `raw_args`); `plaintext_tool_leaks`, `plaintext_tool_leak_snippets`, `fallback_parser_triggered`; `http_status`, `error_kind`, `error_message` (redacted/truncated); `tool_rounds`, `content_preview` (first 300 chars); `expect_pass`, `failures`; plus `request_count`, `tool_names_called`, `gate_action`, `dry_run_tools` and `think_field_sent`.

Additional lossless fields: untruncated `content` and concatenated `reasoning`; untruncated `http_error_body` (credential tokens redacted only); `system_prompt`, `image_paths`, `full_messages` (with `reasoning_content`, `tool_calls` and `tool` messages), `plaintext_fallback_used`, `raw_plaintext_before_parse`, `tool_loop_audit` (one entry per request), `outbound_requests` (base64 image data replaced by `<image sha256=... bytes=... dims=...>`), nested `timings` (incl. `first_reasoning_ms` and `first_content_ms`), nested `usage` (incl. `flm_prefix_cache` and `dflash`), `perf_turn`, `raw_sse_path`, `raw_sse_event_count`; routing audit `decision` (`model`, `raw_state`, `raw_questions`, `raw_response`, `needs_escalation`, `esc_thr`, `full_prob`, `full_thr`, `tool_tier`, `initial_effort`, `action`, `routed_to_escalation`, `gate_skip`, `images_attached`, `images_sent`, `gate_image_dims`, `latency_ms`, `timeout_ms`, `queued_ms`, `err`), plus `hops`, `fallback_reason`, `offline_reason`, `final_path`, `answered_by` and `final_model`. Scalar request fields come from the last request in a multi-round run; token counts and durations are sums; timing/speed figures use backend-reported usage when present, otherwise client-side derivations from TTFT/total time.

The runner preserves original sequential order for ungrouped cases and runs distinct `concurrency_group` values in parallel. It uses the existing `%APPDATA%\Saccade\config.toml` (or platform data dir), so the configured endpoint/model/tool tiers apply. Because a release build is a Windows GUI-subsystem executable, external scripts should pass `--out` and wait for the process (`Start-Process ... -Wait`, `cmd /c start /wait`, or poll the output file).

## Keys

Global shortcuts (configurable in Settings, applied after a restart):

| Shortcut | Action |
|---|---|
| `Alt+Q` | Open Saccade and focus the prompt |
| `Alt+Shift+Q` | Capture the current window and open Saccade with it attached |
| `Ctrl+Alt+Q` | Start the region selector, then open Saccade with the crop attached |
| `Ctrl+Shift+Q` | Take the selected text from the foreground window into the prompt |
| `Ctrl+Alt+S` | **Solve this problem**: capture the foreground window, start a fresh conversation, and send it right away with a solve prompt — answer streams without any typing |

**Start with Windows** is a checkbox in Settings → Appearance. It writes the standard per-user Run entry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Saccade`) pointing at the executable that is running, with `--hidden`, so sign-in starts the app in the tray with no window and `Alt+Q` opens it instantly. There is no Windows service, no admin rights, and no scheduled task; unchecking removes the entry. To remove the app entirely: quit it from the tray, delete the exe, and optionally delete `%APPDATA%\Saccade` (config, chats, notes, logs, encrypted key).

**Screenshot size (v0.1.0-prealpha.19):** a 2K target. Attachments are scaled so the longest edge is at most `screenshot.max_edge` (default 2560 px) and the area is at most `screenshot.max_pixels` (default 4,096,000 px = 2560×1600), so a 2K screen passes through untouched while 4K captures become 2560×1440. Saccade launches FLM with `--img-pre-resize 0` (original size; the earlier `-r 3` pre-resized to 1080 px height). Settings → Screenshots exposes both caps plus JPEG quality/format.

Which model is served changes how much of that image reaches the model. **Qwen3.5** (`qwen3.5-dflash2:9b`): FLM rounds each side to a multiple of 32 px and one 32×32 block is one soft token, so a 2560×1600 capture is ~4,002 image tokens (2560×1440 ~3,600; 1024×640 was 642). **Gemma 4 family — Gemma4 and Nemotron Bolt E4B** (`nemotron3.5-bolt-dflash:e4b`): the vision tower has a token budget, not a resolution cap. Saccade sends `image-max-tokens` with the configured budget (`screenshot.image_max_tokens`, default 1120, the largest FLM allows: 70/140/280/560/1120; 0 = leave the model default of 280). At 1120 a 2560×1440 capture is downscaled by FLM to 2112×1200 (~1,101 tokens, 48×48 px per soft token); at the model default 280 any big screenshot collapses to about 1008×624 (~274 tokens). The request log lines `vision=` / `image_max_tokens=` show which grid was used. FLM's docs measure Qwen3.5-9B image TTFT around 9 s at 1080p, 16 s at 2K and 47 s at 4K, so 2K trades latency for accuracy.

**Hybrid routing pipeline (config v14, provider- and model-agnostic):** Saccade resolves every backend through three abstract config roles — `backends.primary` (default local/fast chat, any OpenAI-compatible endpoint), `backends.escalation` (optional secondary chat backend, local or remote; never required online at startup or on primary turns) and `routing.decision` (optional lightweight pre-routing gate that returns structured probabilities before generation). The pipeline itself hardcodes no model name, vendor name, hostname, request flag, tool assignment or gate prompt: labels come from `display_name` → `model` → role name, thinking is injected only when `thinking_param` and `thinking_override` are both set (`null` omits the field entirely, so any OpenAI-compatible server works), and effort injection is skipped when `reasoning_effort_param` is `null` or `reasoning_effort_levels` is empty. URLs are joined through one normalizer (`base_url` + path, never double-prefixing `/v1`). Config v11→v12 migrates the legacy `[backend]` / `[escalation]` tables into these roles (legacy `reasoning_param`/`reasoning_on_value`/`reasoning_off_value` fold into `thinking_param`/`thinking_override`, any legacy secondary fallback model is dropped; `offline_fallback_mode` accepts the old aliases); v12→v13 resets the old default 9-name `escalation.forward_tools` list to empty (= every real non-routing tool) and default `history_cap` to 0 (= full history); v13→v14 raises the old tool-round cap of 4 to the configurable `tools.max_tool_rounds` default 12 and adds `tools.max_repeat_tool_failures` (default 3); v15→v16 points the default escalation route at the Glimmer router (`http://100.115.202.41:18080/v1`, model `glimmer-1.5-30b`, no API key of its own) with `sticky_after_escalation = true`, low default effort in `chat_template_kwargs`, and migrates the old direct ron-only Glimmer route (`100.123.186.87:8080`, `glimmer-gsq-rco-iq2_xs`, `STRATA_API_KEY`) or an untouched localhost placeholder to it; any other configured escalation endpoint is left as is.

Routing flow per turn: sticky escalation → decision gate (skipped while sticky, on manual retries, or while the breaker is open) → primary. The gate sends one POST (`{base_url}{endpoint}`) with `model`, compact char-bounded `state` (no tool schemas/system prompt), optional `media` (PNG/JPEG/WebP data URLs) and configured `questions`: `needs_escalation` (`noul`), `tool_tier` (`choice` none/basic/full) and, only when effort injection is enabled, `initial_effort` (`choice` restricted to the configured levels). A per-question `"error"` inside an HTTP 200 nulls only that field; any timeout, non-2xx, invalid JSON or unavailable model degrades to `primary` with tier `full`. Readiness is probed via `models_endpoint` and cached for `probe_interval_s`. Tooling is three pre-serialized `bytes::Bytes` blobs (`none` / `basic` / `full`) swapped atomically on config reload, each with built-in escape hatches: `request_more_tools(tier, reason)` widens the tier (capped by `max_tier_upgrades_per_turn`), `escalate_reasoning(reason)` hands the raw turn to the escalation backend (capped by `max_escalations_per_turn`), and `return_to_primary(reason)` (exposed on escalated turns when `supports_return_to_primary_tool`) hands it back and clears sticky state. Manual controls on the last answer: **Retry on `<escalation_label>`**, **Retry with Full Tools**, **Back to `<primary_label>`**. When a backend has `sanitize_tool_call_args`, historical `tool_calls[].function.arguments` are normalized into JSON object strings before sending.

**Tool-message repair at serialization:** before any request is sent (primary or escalation), `chat::messages_to_api` keeps each tool-result run contiguous after its assistant `tool_calls` message, defers tool-produced images (screen captures) until the run ends, pairs blank or missing tool-result ids with the next unused pending call, and drops orphan results that no assistant call can answer. Routing meta-tool calls (`request_more_tools` / `escalate_reasoning` / `return_to_primary`) are stripped from escalation history together with their tool results, and an empty trailing streaming placeholder is never counted or serialized. This prevents strict chat templates (e.g. templates that raise `tool message has no name and no matching tool_call_id`) from rejecting a valid conversation.

**Tool-round budget and stuck-loop guard:** primary, escalation and web-research chaining share `tools.max_tool_rounds` (default 12, range 1–64). When the round cap is reached, Saccade makes one final request with tools omitted and a brief instruction to answer from the collected tool results while clearly flagging anything unverified. Identical failing `(tool, arguments, error)` calls are tracked within the turn and stop the loop after `tools.max_repeat_tool_failures` repeats (default 3, range 2–20); remaining queued calls receive a skipped tool result so no tool call is left unanswered. The `Stopped after N tool rounds.` / early-stop notice is a separate notice label on the message, never glued onto assistant text, and the synthesis instruction is request-only (not shown as a user message and not saved to history).

**Plaintext tool-call recovery (`tools.plaintext_tool_fallback`, default on):** when a local model writes a tool call as chat text instead of a structured `tool_calls` entry (`web_search{query: "..."}`, `sympy{operation: "solve", ...}`), a strict whole-message parser turns an exact call naming an enabled tool with valid arguments into the normal tool call. Recovery accepts the turn's tier specs plus every tool registered for the current config, so a model that calls `web_search` on a decision-gate `none` tier still gets a real search; the research addendum is only added to the system prompt when the turn's tool list actually carries a research tool. Prose around a call still never triggers it, and the escalated path does not run it.

**Thinking/temperature pairing:** the same `thinking_request` flag that decides whether the thinking toggle is serialized decides the temperature: `think=false` uses `backends.primary.temperature` (default `0.0`) and `think=true` uses `backends.primary.thinking_temperature` (default `1.0`) through `BackendConfig::effective_temperature`. The `request sampling:` line shows the actual serialized fields, so a non-default configured temperature is visible there. When the primary backend emits a tool call as plain text (e.g. `capture_screen{}`), the strict `tools.plaintext_tool_fallback` recovery (default `true`, set `false` to disable) accepts only a whole message that is exactly one advertised `name{...}` call with valid argument keys; prose mentioning a tool name never matches.

Fast-fail circuit breaker (`routing.breaker`): `Closed → Open` immediately on a hard network error (`ConnectRefused`/`NetworkUnreachable`/`DnsFailed`) or after `consecutive_failures_to_open` timeouts; while `Open` an `ArcSwap` snapshot + atomics check returns `FastFallback` in well under 2 ms with zero packets sent and the turn goes straight to `primary` with the escalation tool stripped. `routing.breaker.probe_timeout_ms` defaults to 3000 ms (v17 migrates the old 400 ms default) because a public HTTPS endpoint behind Cloudflare/tunnel spends a few hundred ms on DNS+TLS+WAN before its first byte, while a tailnet router answers in ~1 ms — a 400 ms probe marked a healthy public endpoint offline and opened the breaker. A single-flight `HalfOpen` probe (`compare_exchange`) is allowed after `open_cooldown_ms`; other turns bypass meanwhile; a failed probe doubles the cooldown up to `max_cooldown_ms`, a success resets to `Closed`. The escalation host's address is resolved once and cached (`reqwest .resolve(host, addr)`, refreshed off the hot path), and `primary` / `escalation` / `decision` each own a dedicated HTTP pool. The pinned address carries the URL's real destination port — an `https://` URL with no explicit port resolves to `:443` (v39 fixed a scheme-blind `:80` default that pinned the TLS client to the plain-HTTP listener, producing connect errors the Settings endpoint test never saw because that test resolves normally); resolution also prefers an IPv4 answer when one exists so a half-routed IPv6 path cannot make the breaker look offline alone. TLS handshake failures classify as `TlsFailed` (`tls_failed`) instead of falling through to `connect_refused`. On a pre-output failure, `routing.offline_fallback_mode` decides: `stay_on_primary` (default) re-asks on primary with the configured notice `<escalation_label> offline (<reason>) — answered on <primary_label>` (or `<primary_label> offline` when the breaker skipped the call), while `error_only` shows the explicit notice and a Retry button only — never an unconfigured model. Mid-stream failure keeps the partial text, appends `<escalation_label> stream interrupted (<reason>)`, offers both retries and never auto-restarts.

Harness latency budgets live in `src/perf.rs` (`perf turn: path=<primary|escalation|fast_fallback> harness_us=… schema_us=… serialize_us=… dns_cached=… warn=<none|budget_exceeded>`); requests are serialized straight into a pre-sized buffer, tier attach is an O(1) `Arc`/`Bytes` clone, and the gate `state` is built into a reusable buffer. Other log lines: `decision gate: model=… latency_ms=… needs_escalation=… tool_tier=… full_prob=… initial_effort=… images=… action=<escalate|primary|breaker_skip|degrade_full> err=…`, `breaker transition: from=… to=… reason=… cooldown_ms=… rtt_ms=…`, `escalation offline: reason=… fast_bypass=… failover_ms=… mode=…`. No secret, API key value or header is ever logged. `saccade.log` also keeps `escalation trigger:`, `escalation target:` and `escalation finish:` lines (with `offline_reason` / `answered_by`). Header pills show `<escalation_label>: online (<rtt> ms)` / `offline (<reason>, retry in <X>s)` and `<decision_label>: ready|off`. Everything is editable under Settings → Routing & backends.

**Seeing what the model saw:** every attached or captured image now shows a thumbnail in the composer, message or tool result. Click it to open **“Image the model saw”** — the exact decoded copy that was sent (after the resize/JPEG-or-PNG encode), with its label, dimensions, format and size. Each capture also logs `attachment: <label> raw W×H → sent W×H <mime> ~KB (max_edge, q)` in `saccade.log`, so you can compare the original window size with what actually reached the model. If text is still too small, raise Settings → Screenshots → Max edge (or choose PNG / higher JPEG quality) and reopen the thumbnail to check.

**Capture targets:** pressing Screenshot or Solve while the Saccade window itself has focus now captures the window you were looking at before Saccade opened, not Saccade's own window; Saccade is hidden while the screen grab is taken so its window cannot cover the captured content. `capture_screen` prefers the focused window's own pixels (sharper text, right monitor on multi-monitor setups) and falls back to the monitor under the cursor; if a tool opened a URL/app, the next capture checks the screen instead so the new window is included.

**Math formatting:** inline `$...$` math now flows in the text line on the same baseline as the words around it (it was previously rendered as a separate centered line, which broke paragraphs into ragged fragments); `$$...$$` display math takes its own centered line; subscripts/superscripts, fractions and square roots are baseline-aligned. (The cause was an inverted `inline` flag from the Markdown viewer's math callback, plus vertical-centering instead of baseline layout.)

**Type into your selected text box (new `type_text` tool):** click into the text box you want filled (in any app), then ask Saccade to type/enter/fill something in. The model calls `type_text` with the text (optional `replace: true` to select-all first, `submit: true` to press Enter afterwards); Saccade asks for your Allow/Deny confirmation, switches back to the window you were in, hides its own window, types the text as Unicode keyboard input (any highlighted text is replaced) and returns. Typing is refused unless a foreign window is known, and it never runs without the confirmation click. Active window tracking now updates while Saccade is open, so clicking a text box after launching it also works.

**Lean prompts (v0.1.0-prealpha.15, still in effect):** the shipped system prompt plus the always-on tool note shrank from ~5,640 chars (~1,415 est. tokens) to ~2,860 chars (~715); local tool schemas from ~8,130 chars (~2,035) to ~4,570 (~1,145); and research tool schemas (Automatic/Research mode) from ~5,790 (~1,449) to ~3,090 (~775). Screenshots were cut to a 1024 px long edge in v0.1.0-prealpha.15, raised to FLM's 16 MP maximum in v0.1.0-prealpha.18, and set to a 2K target in v0.1.0-prealpha.19 (see Screenshot size above). Old screenshots from earlier turns are not resent (kept locally and replaced by a text note in the request), each search-result snippet is capped (default 240 chars), extracted source text is capped at 2,500 chars (was 6,000), and prior conversation history is limited to `history.max_tokens` (default 1024; 0 = only the context-window limit). `tests/audit_dump.rs` prints the exact per-section breakdown (`cargo test --test audit_dump -- --nocapture`).

**Request logging:** every request logs redacted lines to `saccade.log` — `request sections:` (char/estimated-token size of system, tools, messages, user text, history, assistant text, tool results, each image's sent dimensions/mime/base64 length, live time), `request tools:` (each tool's char/token cost), and `request sampling:` (the **actual non-message JSON fields from the request template**, e.g. `fields=[max_tokens=640 model=… stream=true stream_options={"include_usage":true} temperature=0.0 think=false]`, plus `think_field=` / `configured_toggle=` showing whether the thinking toggle really made it into the body, tools count, tool_choice, and explicitly `absent` response_format/top_p/top_k/min_p/penalties). `think` is only present when `backend.reasoning_param` has a non-empty value for the current mode; config migration v8 switches the legacy `reasoning_effort` + on=`low` + empty-off shape to `think`/`true`/`false` (other custom toggles are preserved). Tool-schema token estimates use 3.1 chars/token (calibrated against FLM's reported `prompt_tokens` for JSON schemas) instead of the 4 chars/token prose ratio. When the response finishes, `request finish:` records `finish_reason`, token counts and `max_tokens`; `response usage:` records FLM's `decoding_speed_tps`, `prefill_speed_tps`, `prefill_duration_ttft`, `decoding_duration`, `cached_tokens`, `active_kv_tokens`, `prompt_tokens`, `completion_tokens`, plus the estimate and delta; and `response vs estimate:` repeats the per-section estimates beside FLM's reported numbers. FLM launches also log `FastFlowLM launch timing: spawn_call_ms=… port_ready_ms=… polls=…` for correlating startup stalls. `request sampling:` also records `context_tokens` (default 32768, matching FLM `-c 32768`), `screenshot_max_edge`, `screenshot_max_pixels`, `vision=` and `image_max_tokens=`. No message text, image data or secrets are logged.

**TPS marker:** the header shows the decode speed. While an answer streams it shows a live estimate (`~41 tok/s`, from streamed characters, ~4 chars/token); when the response finishes it switches to the backend-reported `decoding_speed_tps` (e.g. `41.2 tok/s`). The same figure is appended to the post-turn status line (`done · prompt 512 tok · answer 238 tok · 41.2 tok/s`) and each response logs `response usage: decoding_speed_tps=...`.

**Fresh chat after a pause:** if you don't return to Saccade for 5 minutes (or leave it idle that long after an answer), the next chat starts a new conversation — the window opens blank and the previous chat stays in History. The threshold is `ui.new_chat_after_minutes` in Settings → Appearance (default 5, 0 = never). Sending a new message after a long idle gap also starts fresh, keeping what you just typed or attached.

Inside the window: **Enter sends** the message immediately (Shift+Enter adds a newline), **Escape** hides the window and returns focus, the tray menu has Show / Settings / Quit. The header buttons (New, History, Settings, Hide) are painted vector icons — the gear, plus, clock, refresh and close are drawn from strokes, and the alert badges use painted glyphs too — so nothing depends on a symbol or emoji font being packaged. The brand mark is a painted vector eye in a rounded tile; the same artwork is rasterized for the window/taskbar icon and the tray icon (with a stock-icon fallback if the HICON cannot be created). They sit on their own top row next to the title; the second row holds the research mode, the **model selector** filled from the backend's `/models` endpoint (with a Refresh entry), and the TPS marker. Selector widths are measured from the available space, the model name is ellipsized to fit its box, and the TPS marker is dropped on very narrow windows, so nothing overlaps or clips down to the 320 px minimum width. Picking a model saves it to the config.

## What it does

Saccade answers quick questions about what is on your screen, using a model running on your own laptop's NPU:

- Explain an equation, diagram, error message, or piece of code on screen
- Summarize or rewrite selected text
- Interpret an active window, a screen region, or a pasted image
- Answer a quick factual question, or help with a calculation
- Help with academic work on your own terms — a hint, an explanation, or a full solution
- Exact symbolic math (SymPy: differentiation, integration, equation solving, matrices) through a local tool
- Optionally research a topic on the free web (Offline by default), with cited sources

The interaction is deliberately small:

1. Press a shortcut from any normal application.
2. A compact window appears and the prompt field is already focused.
3. Ask. The answer streams in, rendered with code, tables, and math.

### Streaming notes

The client does not assume how a backend frames streamed text. Each generation has one `StreamState` (`src/provider.rs`) with a separate `TextStream` (`src/stream.rs`) for answer text and reasoning text, plus its own tool-call slots. The first text frame is applied as a delta; if the next frame repeats the whole buffer and extends it, the client switches that channel to **cumulative-snapshot** mode, where each frame replaces the buffer instead of being appended (a snapshot that only extends the previous one is reduced to its new suffix; one that rewrites earlier text replaces the whole buffer). This handles both standard incremental token streams and backends that send the accumulated response on every chunk.

Events are explicit (`ContentDelta`, `ContentSnapshot`, `ReasoningDelta`, `ReasoningSnapshot`, `Finished`, `Error`) and tagged with a generation number; the UI appends deltas once, replaces on snapshots, and drops events from a cancelled or superseded generation. Partial text survives cancellation and interrupted streams with an error shown.

### FastFlowLM support

`backend.auto_start` (default on) makes Saccade keep FastFlowLM ready: at startup (including the hidden login start) it checks the backend port — `http://127.0.0.1:52625/v1` by default — and, if nothing answers and no `flm` process is already running, launches FLM hidden in the background, logging to `logs/flm.log`. The server loads the model at launch, so the first hotkey request is already warm. `backend.executable` (default `flm` from PATH) and `backend.arguments` are editable in Settings → Model backend; the Settings dialog shows the exact effective launch command (or why the current template is invalid) as you type. The FLM process is left running when Saccade exits. A `BackendReady` event refreshes the model list as soon as the port answers.

Verified-fastest defaults (pre-alpha.11, for `qwen3.5-dflash2:9b`): model `qwen3.5-dflash2:9b`, arguments `serve {model} -c 32768 --port 52625 --pmode turbo --prefix-cache-mb 4096 --prefix-slots 8 --prefix-min-gain 64 --prefix-min-boundary 128 -r 3`; `FLM_DISABLE_SPECULATION` is removed from the child environment so the DFlash2 draft stays on. The exact spawned command line is logged at startup (`FastFlowLM launch: …` in `logs/saccade.log`, `[saccade] launching: …` in `logs/flm.log`). The config migration only replaces fields still equal to the pre-v5 defaults; user-edited flags, model names, temperatures and custom reasoning fields are preserved. Request defaults: non-thinking `think: false` with `temperature: 0.0`, thinking `think: true` with `temperature: 1.0`, always `stream: true` and `stream_options: {include_usage: true}`, with penalties/top_k/min_p/response_format left unset. Each response's usage chunk is logged (`decoding_speed_tps`, `prefill_speed_tps`, `prefill_duration_ttft`, `cached_tokens`, `active_kv_tokens`) so Saccade's speeds can be compared with direct FLM calls.

Launch normalization (pre-alpha.9): the executable field may be a bare program, a quoted path, or a whole pasted `flm serve ...` command; tokens after the program are treated as arguments. The arguments template is tokenized individually (quotes honoured), `{model}` is replaced, a pasted `flm` prefix is dropped, and the launch is rebuilt strictly as `serve <model> <options…>`: `serve` and the model appear exactly once, duplicated copies from a pasted full command are collapsed (and logged), every other token must be an option with its own value, and `--port` is always present and must equal the backend URL port. Before launch, duplicate options (`-c` twice), conflicting `--port` values, a stale model name in the arguments, or any other stray positional argument are rejected with a message naming the token — these were the causes of FLM's `Error parsing arguments: too many positional options` exit 1. The full command line is written to `logs/flm.log` as `[saccade] launching: …` before the process starts, and if FLM exits during startup its actual output (stderr) is shown in the window's red error line together with the exit code.

### Updates and single instance

- **Self-update:** on startup (and via Settings → Updates → "Check for updates now") Saccade asks GitHub Releases for the latest `v*` tag and compares it with its own Cargo version. If newer, it downloads the `*-win64.exe` asset to `%APPDATA%\Saccade\updates\` (must be a PE, size checked against the release), renames the running exe to `saccade.old.exe`, moves the new one into place, and restarts itself with `--wait-instance` (deleted leftovers are cleaned on next start). The check contacts `api.github.com` only; set `ui.auto_update = false` (or untick it in Settings → Updates) to stay offline.
- **Single instance / running the downloaded exe:** only one Saccade runs at a time (named mutex `Local\SaccadeInstance`). Double-clicking a newer downloaded exe while one is running signals the old instance to exit, replaces its executable, and starts the new build — no need to quit from the tray first. Launching the same or an older build just raises the running window and exits. `%APPDATA%\Saccade\instance.txt` records the running pid/exe/version for this hand-off.
- **Hotkeys raise the window:** every hotkey (`Alt+Q`, screenshot, region, selected text, Solve) brings Saccade to the foreground and focuses the prompt box, using a Win32 `SetForegroundWindow` raise (with the `AttachThreadInput` fallback) retried on the next frame rather than relying only on egui's focus request.
4. Press Escape. Focus returns to what you were doing.

## Design principles

- **Instant invocation.** Warm hotkey-to-visible target: 30 ms.
- **Near-zero idle cost.** Event-driven, sleeps when hidden, no polling, no timers.
- **Native.** Rust and Win32; no Electron, no WebView, no embedded browser.
- **Coherent native visual system.** A pure-egui design-token layer (`src/design.rs`) applies a shadcn/ui-inspired neutral zinc palette, light/dark tokens, typography, radii and reusable primitives (cards, buttons, badges, tabs, switches, alerts, dialogs) without HTML, CSS or JavaScript.
- **Clean captures.** Screen captures hide Saccade first, forbid the DWM show/hide fade, and wait until the composited desktop has stopped changing where the window was, so the shot never shows a translucent ghost of the app.
- **Chrome yields to the conversation.** In a phone-shaped window the header collapses to a single row (mark, mode/model selectors, actions) and the composer drops its hint row and starts at one text row, so the chat keeps the majority of the height instead of a sliver.
- **Conversation fills the window.** The chat column is sized from the panel's height before it enters the horizontal centering wrapper, so the conversation runs all the way down to the composer instead of ending in a thin strip at the top of the panel.
- **Phone-shaped by design.** The window is responsive from 320 px wide: the header sheds its wordmark, composer actions wrap, dialogs clamp to the viewport, settings tabs wrap, and conversation text stays in a readable centered column when the window expands wide.
- **Glimmer router by default for escalation.** The default config points the escalation backend at the Glimmer router (`glimmer-1.5-30b`, ron preferred with richard failover, no client key needed). Once a chat escalates, sticky routing keeps its follow-ups on that backend (`sticky_after_escalation = true`), and the default effort goes in `chat_template_kwargs` at `low` because Glimmer at high/xhigh spends its budget on reasoning and returns no answer.
- **Local by default and only.** The initial release targets one backend: FastFlowLM on the AMD XDNA2 NPU, via an OpenAI-compatible API on `127.0.0.1`. No accounts, subscriptions, telemetry, analytics, ads, or cloud dependencies.
- **Screen awareness on request only.** Capture happens only after an explicit user action. No continuous recording, no background screen analysis.
- **Small surface.** No app launcher, no marketplace, no dashboards, no multi-agent orchestration.
- **Honest performance.** Targets are engineering goals; they are measured, not assumed.

## Reference hardware

Windows 11 laptop, AMD Ryzen AI 7 PRO 350, AMD XDNA2 NPU, Radeon 860M integrated graphics, NVIDIA RTX PRO 1000 Blackwell (8 GB), 32 GB RAM.

The dedicated GPU should not be woken just to draw the interface.

## Target performance

| Metric | Target | Max acceptable |
|---|---:|---:|
| Warm hotkey-to-visible latency | 30 ms | 75 ms |
| Hotkey-to-input-focus latency | 40 ms | 100 ms |
| Dismissal latency | 20 ms | 50 ms |
| Active-window capture | 75 ms | 150 ms |
| Screenshot preparation | 100 ms | 250 ms |
| Cold startup | 250 ms | 750 ms |
| Idle RAM (app only) | 30 MB | 60 MB |
| Idle CPU | ~0% | 0.1% avg |
| Executable size | 15 MB | 30 MB |

Inference latency is reported separately from application overhead. An image encoder taking one second must not make the window take one second to open.

## Planned architecture

| Component | Implementation |
|---|---|
| Windows integration | `windows` crate + native Win32 APIs |
| UI | Lightweight native Windows UI (egui as a candidate, selected on measured results) |
| Networking | `reqwest` |
| Async runtime | Tokio |
| Serialization | Serde |
| Imaging | `image` crate + native Windows facilities |
| Global shortcuts | Win32 `RegisterHotKey` |
| Screen capture | Windows Graphics Capture, with a native fallback |
| Credential storage | Windows DPAPI / Credential Manager |
| Configuration | Local TOML |
| Conversation storage | Lightweight local files, loaded on demand |
| Logging | Local rotating diagnostic logs |

See [`docs/DESIGN.md`](docs/DESIGN.md) for the full specification.

## Roadmap

1. **Phase 1 — Minimal working assistant.** Resident window, global invocation shortcut, immediate focus, local FastFlowLM streaming, cancellation, instant dismissal, baseline measurements.
2. **Phase 2 — Screen awareness.** Active-window capture, region selection, clipboard images, selected text, native multimodal requests.
3. **Phase 3 — Everyday usability.** Markdown/code/math rendering, conversation management, local model profiles, configuration, tray icon, startup behavior.
4. **Phase 4 — Personal assistant tools.** A small, permission-controlled local tool set (calculator, SymPy, open app/file/folder/URL, filename search, read a selected file, clipboard copy, local note) plus optional free web research (Wikipedia, Wikidata, arXiv, Crossref, PubMed, webpage reader).
5. **Phase 5 — Optimization and release.** Profiling, resource and battery measurement, reliability, privacy and endurance testing, packaging.

## Local tools

On by default (`tools.enabled`, migration v3) and model-initiated; side-effecting tools need in-app confirmation, except the pure-math tools (`calculator`, `math`, `sympy`), `capture_screen`, `open_url` (any http/https page) and the web-research tools, which run without a prompt (owner decision). `sympy` is always advertised: Saccade embeds a Python 3.12.10 + SymPy 1.14.0 + mpmath 1.3.0 bundle (`assets/python-bundle.zip`, unpacked once to `%APPDATA%\Saccade\tools\python`) and prewarms the extraction at startup, so no user install or path is needed (`tools.python_path` can still override it). SymPy runs in a warm persistent worker (`sympy_tool.py --worker`, one JSON request per stdin line) so normal expressions answer in a few milliseconds instead of paying Python + SymPy import on every call; one-shot spawning remains as a fallback. `math` is pure Rust (exact simplify/expand, differentiate, integrate, solve linear/quadratic, substitute, evaluate, matrices).

`calculator` (exact rational/complex arithmetic), `math` (pure-Rust symbolic + matrices), `sympy` (bundled Python + warm worker), `open_app`, `open_path`, `open_url` (fire-and-forget `ShellExecuteW`), `search_files`, `read_text_file`, `copy_to_clipboard`, `create_note`, `capture_screen`, `type_text`. `type_text` (owner request 2026-12-28) types into the text box the user selected: it always needs the Allow/Deny prompt, caps text at 20,000 characters, targets only a foreign window (never Saccade's own), and sends Unicode keystrokes via `SendInput` (no clipboard use, no shell). `capture_screen` lets the model look at the screen when it decides the request needs it ("what does this error mean", "what's on my screen"); it runs without an Allow/Deny prompt (like the web-research tools), hides the Saccade window for the shot so the capture shows what was behind it, captures the monitor under the cursor, and returns the image to the model as a tool result (sent on as an image part in the following user message, since chat completions has no image slot in `tool` messages). There is no shell tool. SymPy runs through a local Python interpreter (`tools.python_path`, auto-detected when empty, `tools.sympy_timeout_s` timeout) and accepts only whitelisted operations with validated arguments.

## Optional web research

Off by default (mode **Offline**). Modes: Offline / Automatic / Research (asks the model to cite sources). Everything is free and key-less; no telemetry; retrieved text is treated as untrusted data.

| Tool | Source | Notes |
|---|---|---|
| `web_search` | SearXNG JSON API (your instance, `research.searxng_url`) | empty by default; URL must be set in Settings (may be a loopback, LAN or tailnet/Tailscale Serve address) |
| `search_wikipedia`, `read_wikipedia` | en.wikipedia.org Action API | plain-text extracts |
| `query_wikidata` | wikidata.org API | search or Q-id record, claims as P-ids |
| `search_arxiv`, `read_arxiv` | export.arxiv.org Atom API | metadata/abstract only, no PDF download |
| `search_papers`, `lookup_doi` | api.crossref.org | bibliographic metadata, abstracts where available |
| `search_pubmed`, `read_pubmed` | NCBI E-utilities | PMID search; abstract text |
| `read_webpage` | direct HTTP(S) | HTML → text, query-based passage selection |

Safeguards: http(s) only, no userinfo, localhost/internal names and private/loopback/link-local/CGNAT/multicast targets refused, redirects (max 4) re-validated per hop, resolved address pinned, 4 MB response cap, per-request timeout, minimum request spacing (`research.min_interval_ms`, default 1000; 3 s for arXiv), HTTP 429/503 get one polite wait-then-retry and then surface Retry-After, output framed as external content, stable `[S#]` citations, no invented citations allowed.

One deliberate exception to the address rule: the SearXNG URL you type into Settings is trusted as an endpoint, so it may be on `localhost`, a LAN address, or a tailnet address such as `https://scabbers.tail412327.ts.net:8888`. Only that exact scheme://host:port origin is exempt; the same host reached through `read_webpage` is still refused.

Fetching: responses are kept in an in-memory TTL cache (30 s for news/current-events queries, 5 min for stable reference queries; "right now"/"breaking" queries are never cached) and each resolved origin gets a pooled keep-alive/HTTP2 client (TCP_NODELAY, 90 s idle pool) instead of a new client per request.

Known limitations: English Wikipedia only; no PDF parsing; HTML charset detection is UTF-8/lossy only; Wikidata claims are printed as raw P-ids without labels; Crossref abstracts are often absent; cache is per-process memory only; SearXNG must have JSON output enabled.

## Verification and known limits

Measured on the Linux development host (2026-12-27):

- `cargo test --lib` (with `SACCADE_TEST_PYTHON` pointing at a SymPy venv): **334 passed, 0 failed**; without the env var the same suite passes with the warm-SymPy benchmark skipped. Includes the streaming regression suite, tool-result image conversion, `capture_screen`, FastFlowLM command construction, updater parsing, config migration v4→v5, live date/time injection on every request path (chat, retry, screenshot, tool follow-up) with a byte-identical static prefix, the headless `--bench` parser/dry-run/telemetry/mock-server tests and the mock-server turnaround benchmark below.
- **Tool-call turnaround (pre-alpha.11, mock loopback FLM/SearXNG, release build; ms from "tool call finished" to "next POST handed to HTTP stack"):** calculator p50 0.06 / p95 0.09; symbolic math p50 0.06 / p95 0.09; linalg p50 0.06 / p95 0.06; mocked `open_url` p50 0.05 / p95 0.05; cached web search p50 0.05 / p95 0.06; uncached web search harness p50 0.08 / p95 0.09 (mock RTT excluded, counted as `external_wait_ms`); warm SymPy worker p50 1.07 / p95 11.30 (max 40.46 on the heavier solve path; one-shot spawn was p50 212 / p95 394). 227 mock FLM requests reused 1 keep-alive connection. Every p95 is under the 20 ms budget; `tool-turnaround …` log lines carry `parse_dispatch_ms`, `exec_ms`, `external_wait_ms`, `rebuild_serialize_ms`, `http_send_ms`, `total_turnaround_ms`, `harness_ms`.
- `cargo check --target x86_64-pc-windows-gnu` type-checks the whole crate including `src/app.rs` and the binary; `cargo build --release --target x86_64-pc-windows-gnu` linked `saccade.exe` at **25,210,880 bytes** (24.0 MiB; larger than the 15 MB original target because `assets/python-bundle.zip` embeds CPython 3.12 + SymPy). Smoke-launched `--hidden` on the Windows scratch host: process `saccade` started, responding, 92 MB working set, wrote `instance.txt` (pid / exe / `0.1.0-prealpha.13` / `--hidden`), logged the exact FLM launch line and `bundled Python ready`. Global hotkeys and window behaviour still need an interactive desktop session to test.
- `SACCADE_SEARXNG_URL=https://scabbers.tail412327.ts.net:8888 cargo run --example research_probe -- --suite`: **11/11 providers answered** — SearXNG web search 1.25 s, Wikipedia search 1.3 s, Wikipedia read 0.2 s, Wikidata 1.2 s, arXiv search 3.0 s, arXiv read 2.7 s, Crossref search 3.5 s, DOI lookup 0.1 s, PubMed search 2.2 s, PubMed read 1.0 s, webpage read 1.1 s. (Times include the minimum request spacing.)
- SSRF guard live checks: `http://localtest.me/` (DNS to 127.0.0.1), `http://localhost:8080/`, `http://169.254.169.254/…`, `http://127.0.0.1:52625/v1`, and `read_webpage` on the SearXNG host `https://scabbers.tail412327.ts.net:8888/healthz` or its tailnet IP were all refused.
- arXiv's *search* endpoint returned HTTP 429 ("Rate exceeded.") from one shared host IP in an earlier run, and answered normally (3.0 s) in the later run; if you see 429, wait and retry.

## Explicitly out of scope

Remote inference, cloud providers, subscriptions, multi-model orchestration, remote authentication, browser automation, plugin marketplaces, cloud sync, user accounts, social features, usage dashboards, unnecessary customization engines.

## License

[MIT](LICENSE)
