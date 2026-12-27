//! Platform boundary. Only the Windows implementation is built; the event types
//! live here so the rest of the app stays readable.

use std::time::Instant;

use image::RgbaImage;

#[cfg(windows)]
pub mod win;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyKind {
    Open,
    Screenshot,
    Region,
    SelectText,
    /// Capture the foreground window and immediately ask the model to solve it.
    Solve,
}

#[derive(Debug)]
pub struct HotkeyEvent {
    pub kind: HotkeyKind,
    /// Monotonic instant recorded by the hotkey thread when WM_HOTKEY arrived.
    pub at: Instant,
    /// Foreground window handle that had focus before Saccade appeared.
    pub prev_hwnd: isize,
    /// Executable name of the previous foreground application, if known.
    pub prev_app: Option<String>,
}

/// A captured image plus optional metadata about where it came from.
#[derive(Clone)]
pub struct Capture {
    pub image: RgbaImage,
    pub label: String,
}

pub enum PlatformEvent {
    Hotkey(HotkeyEvent),
    RegionResult(Option<Capture>),
    SelectedText(Option<String>),
    TrayShow,
    TraySettings,
    TrayQuit,
    /// Non-fatal notice, e.g. hotkey conflict or tray problem.
    Notice(String),
}
