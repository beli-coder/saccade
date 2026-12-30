//! Platform boundary. Only the Windows implementation is built; the event types
//! live here so the rest of the app stays readable.

use std::time::Instant;

use image::RgbaImage;

#[cfg(windows)]
pub mod win;

/// Whether a compositor settle loop must keep sampling. It waits even when two
/// consecutive frames already agree until `min_ms` has passed (so at least a
/// couple of composited frames are covered), keeps waiting while frames still
/// differ, and gives up at `max_ms`. Shared with the Windows capture path so
/// the wait is testable on any host.
pub fn settle_keep_waiting(
    prev: &[u8],
    cur: &[u8],
    elapsed_ms: u64,
    min_ms: u64,
    max_ms: u64,
) -> bool {
    elapsed_ms < max_ms && (prev != cur || elapsed_ms < min_ms)
}

#[cfg(test)]
mod settle_tests {
    use super::settle_keep_waiting;

    #[test]
    fn keeps_waiting_for_the_minimum_even_when_frames_agree() {
        assert!(settle_keep_waiting(&[1, 2, 3], &[1, 2, 3], 10, 60, 400));
    }

    #[test]
    fn stops_once_frames_agree_past_the_minimum() {
        assert!(!settle_keep_waiting(&[1, 2, 3], &[1, 2, 3], 60, 60, 400));
    }

    #[test]
    fn keeps_waiting_while_fade_is_still_changing() {
        // 90% -> 60% opacity between frames: still a ghost, keep sampling.
        assert!(settle_keep_waiting(&[10, 10], &[40, 40], 120, 60, 400));
    }

    #[test]
    fn gives_up_at_the_deadline() {
        assert!(!settle_keep_waiting(&[10, 10], &[40, 40], 400, 60, 400));
        assert!(!settle_keep_waiting(&[10, 10], &[40, 40], 401, 60, 400));
    }

    #[test]
    fn ignores_length_changes_as_unsettled() {
        assert!(settle_keep_waiting(&[1, 2, 3], &[1, 2], 0, 60, 400));
    }
}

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
