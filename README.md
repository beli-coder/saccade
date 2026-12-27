# Saccade

**Press a key. Glance. Ask. Move on.**

> A *saccade* is the rapid eye movement that lands your gaze on what you want to see.
> Saccade is the desktop equivalent: a native, local-first, screen-aware AI assistant for Windows that appears instantly, answers the question about whatever is in front of you, and gets out of the way.

Saccade is a single, small Rust executable that lives quietly in memory and wakes on a keyboard shortcut. It is not a chatbot app, not an Electron shell, and not an AI workspace. It is meant to feel like a feature of the operating system.

## Status

**Pre-alpha — design and scaffolding.** The specification is in [`docs/DESIGN.md`](docs/DESIGN.md). There is no working build yet.

The first milestone is *Phase 1 — Minimal working assistant*: a resident native window, a global shortcut, immediate input focus, streaming answers from a local NPU model via an OpenAI-compatible API, cancellation, and instant dismissal. Performance baselines come before features.

## What it does

Saccade answers quick questions about what is on your screen, using a model running on your own laptop's NPU:

- Explain an equation, diagram, error message, or piece of code on screen
- Summarize or rewrite selected text
- Interpret an active window, a screen region, or a pasted image
- Answer a quick factual question, or help with a calculation
- Help with academic work on your own terms — a hint, an explanation, or a full solution

The interaction is deliberately small:

1. Press a shortcut from any normal application.
2. A compact window appears and the prompt field is already focused.
3. Ask. The answer streams in, rendered with code, tables, and math.
4. Press Escape. Focus returns to what you were doing.

## Design principles

- **Instant invocation.** Warm hotkey-to-visible target: 30 ms.
- **Near-zero idle cost.** Event-driven, sleeps when hidden, no polling, no timers.
- **Native.** Rust and Win32; no Electron, no WebView, no embedded browser.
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
4. **Phase 4 — Personal assistant tools.** A small, permission-controlled local tool set (calculator, open app/file/folder/URL, filename search, read a selected file, clipboard copy, local note).
5. **Phase 5 — Optimization and release.** Profiling, resource and battery measurement, reliability, privacy and endurance testing, packaging.

## Explicitly out of scope

Remote inference, cloud providers, subscriptions, multi-model orchestration, remote authentication, browser automation, plugin marketplaces, cloud sync, user accounts, social features, usage dashboards, unnecessary customization engines.

## License

[MIT](LICENSE)
