//! Vertical chrome budget for phone-shaped windows.
//!
//! The header and composer are fixed chrome around the conversation. In a
//! portrait window (the shape Saccade is used in) full-size chrome took ~250
//! logical px of a ~350 px tall window and left the chat a sliver. This module
//! decides, from the window size alone, when the chrome has to compact; the
//! decision is portable so it can be tested without a window.

/// Below this content height the chrome compacts: the header collapses to one
/// row, the header status line and the composer hint row are dropped, and the
/// text box starts at one row instead of two.
pub const TIGHT_HEIGHT: f32 = 560.0;

/// Content width below which the header drops its wordmark and the composer
/// shrinks its margins.
pub const NARROW_WIDTH: f32 = 420.0;

/// Content width from which the header is allowed to merge its brand/actions
/// row with the mode/model selector row (needs room for both).
pub const COMPACT_HEADER_MIN_WIDTH: f32 = 460.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChromePlan {
    /// Narrow layout: no wordmark, tighter margins.
    pub narrow: bool,
    /// Short window: chrome must compact so the chat keeps most of the height.
    pub tight: bool,
    /// Single header row: mark + selectors + actions together.
    pub compact_header: bool,
    /// Header status line ("stop · prompt … tok") is shown.
    pub show_status: bool,
    /// Composer keyboard-hint row is shown.
    pub show_hints: bool,
    /// Rows the composer text box starts with.
    pub composer_rows: usize,
}

/// Center a fixed-width conversation column inside `ui` and give it the full
/// remaining height of the panel.
///
/// The height is read *before* entering the horizontal wrapper on purpose.
/// Inside a horizontal `Ui`, `available_height()` reports the height of the row
/// laid out so far (~20 px for a label), not the panel's height — sizing the
/// column from it inside the wrapper shrank the conversation to a thin strip at
/// the top of the panel while the rest of the panel stayed empty (the
/// "chat doesn't reach the prompt" bug).
///
/// Returns whatever `add` returns.
pub fn conversation_column<R>(
    ui: &mut egui::Ui,
    max_width: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let avail_w = ui.available_width();
    let avail_h = ui.available_height();
    let content_w = avail_w.min(max_width);
    let side_pad = ((avail_w - content_w) / 2.0).max(0.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        if side_pad > 0.0 {
            ui.add_space(side_pad);
        }
        ui.allocate_ui_with_layout(
            egui::vec2(content_w, avail_h),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(content_w);
                add(ui)
            },
        )
        .inner
    })
    .inner
}

pub fn chrome_plan(width: f32, height: f32) -> ChromePlan {
    let narrow = width < NARROW_WIDTH;
    let tight = height < TIGHT_HEIGHT;
    let compact_header = tight && width >= COMPACT_HEADER_MIN_WIDTH;
    ChromePlan {
        narrow,
        tight,
        compact_header,
        show_status: !tight,
        show_hints: !narrow && !tight,
        composer_rows: if tight { 1 } else { 2 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_window_is_full_chrome() {
        let p = chrome_plan(620.0, 740.0);
        assert!(!p.narrow && !p.tight && !p.compact_header);
        assert!(p.show_status && p.show_hints);
        assert_eq!(p.composer_rows, 2);
    }

    #[test]
    fn phone_aspect_window_uses_single_row_header() {
        // The 601×407 content area from the bug report: two-row header plus
        // hints left the conversation ~100 px tall.
        let p = chrome_plan(601.0, 407.0);
        assert!(p.tight && !p.narrow);
        assert!(p.compact_header, "short wide window merges the header rows");
        assert!(!p.show_status && !p.show_hints);
        assert_eq!(p.composer_rows, 1);
    }

    #[test]
    fn short_narrow_window_drops_rows_it_cannot_fit() {
        let p = chrome_plan(400.0, 360.0);
        assert!(p.narrow && p.tight);
        assert!(!p.compact_header, "too narrow to share one row with the actions");
        assert!(!p.show_status && !p.show_hints);
        assert_eq!(p.composer_rows, 1);
    }

    #[test]
    fn short_but_not_wide_enough_window_keeps_two_header_rows() {
        let p = chrome_plan(450.0, 347.0);
        assert!(p.tight && !p.compact_header);
        assert!(!p.show_status);
    }

    #[test]
    fn tall_narrow_window_keeps_two_rows_and_status() {
        let p = chrome_plan(380.0, 700.0);
        assert!(p.narrow && !p.tight);
        assert!(p.show_status);
        assert!(!p.show_hints, "narrow windows have always hidden the hint row");
        assert_eq!(p.composer_rows, 2);
    }
}
