#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("saccade is a Windows-only application.");
}

#[cfg(windows)]
fn main() -> eframe::Result {
    saccade::app::run()
}
