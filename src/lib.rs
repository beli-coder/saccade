//! Saccade — an instant, lightweight, local-NPU, screen-aware assistant for Windows.
//!
//! The crate is split so that everything except the Windows UI and Win32 glue can be
//! unit-tested on any platform:
//!
//! * `chat`, `config`, `shortcuts`, `sse`, `store`, `math`, `tools` — portable logic.
//! * `provider` — OpenAI-compatible local client (tokio + reqwest).
//! * `platform`, `app` — Windows-only (eframe UI, Win32 hotkeys, capture, tray, tools).

pub mod attachments;
pub mod bench;
pub mod brand;
pub mod bundled_python;
pub mod chat;
pub mod citations;
pub mod config;
pub mod decision;
pub mod design;
pub mod endpoint_test;
pub mod tool_tiers;
pub mod escalation;
pub mod fastpath;
pub mod header;
pub mod flm;
pub mod latex;
pub mod layout;
pub mod logging;
pub mod math;
pub mod perf;
pub mod plot_spec;
pub mod provider;
pub mod remote_health;
pub mod research;
pub mod shortcuts;
pub mod sse;
pub mod store;
pub mod stream;
pub mod tool_loop;
pub mod tools;
pub mod trace;
pub mod update;

#[cfg(windows)]
pub mod app;
pub mod platform;
#[cfg(windows)]
pub mod secrets;

pub const APP_NAME: &str = "Saccade";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// On non-Windows build hosts reqwest uses rustls without a built-in provider,
/// so the ring provider must be installed once before any client is built.
/// On Windows reqwest uses the native TLS stack and this is a no-op.
pub fn ensure_tls_provider() {
    #[cfg(not(windows))]
    {
        use std::sync::Once;
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
        });
    }
}
