#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("saccade is a Windows-only application.");
}

#[cfg(windows)]
fn main() -> eframe::Result {
    // `--hidden` is used by the per-user autostart entry: start in the tray
    // with no window until a hotkey (or the tray menu) asks for it.
    let hidden = std::env::args().any(|a| a == "--hidden");
    saccade::app::run(hidden)
}
