//! Chrome-budget regression check.
//!
//! Builds the same panel stack as `SaccadeApp::ui` at several window sizes and
//! measures the *conversation viewport* — the rect the scroll area actually
//! gets, not the panel's outer rect. The two used to disagree: the column was
//! sized from `ui.available_height()` read inside a horizontal wrapper, which
//! reports the current row height (~20 px) instead of the panel height, so the
//! chat sat in a thin strip at the top of an otherwise empty panel and never
//! reached the prompt (the "chat doesn't extend down to the prompt" bug).

use egui::{vec2, Rect};
use saccade::layout::{chrome_plan, conversation_column};

struct Rects {
    header: Rect,
    composer: Rect,
    central: Rect,
    /// The scroll area's inner rect: the visible conversation viewport.
    conversation: Rect,
}

fn frame(ctx: &egui::Context, w: f32, h: f32) -> Rects {
    let plan = chrome_plan(w, h);
    let nav_pad = if plan.narrow { 8.0 } else { 12.0 };
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(w, h))),
        ..Default::default()
    };
    let mut rects = Rects {
        header: Rect::NOTHING,
        composer: Rect::NOTHING,
        central: Rect::NOTHING,
        conversation: Rect::NOTHING,
    };
    let out = ctx.run_ui(input, |ui| {
        let header = egui::Panel::top("header")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(
                nav_pad as i8,
                if plan.narrow { 6 } else { 8 },
            )))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                if plan.compact_header {
                    ui.horizontal(|ui| {
                        ui.allocate_exact_size(vec2(24.0, 24.0), egui::Sense::hover());
                        ui.allocate_ui_with_layout(
                            vec2((ui.available_width() - 214.0).max(160.0), 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_width((ui.available_width()).max(160.0));
                                let _ = egui::ComboBox::from_id_salt("m")
                                    .width(104.0)
                                    .selected_text("Automatic")
                                    .show_ui(ui, |ui| ui.label("mode"));
                                let model_w = ui.available_width().min(340.0);
                                let _ = egui::ComboBox::from_id_salt("mod")
                                    .width(model_w)
                                    .selected_text("nemotron3.5-bolt-dflash:e4b")
                                    .show_ui(ui, |ui| ui.label("model"));
                            },
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.allocate_exact_size(vec2(70.0, 30.0), egui::Sense::hover());
                            for _ in 0..4 {
                                ui.allocate_exact_size(vec2(30.0, 30.0), egui::Sense::hover());
                            }
                        });
                    });
                } else {
                    ui.horizontal(|ui| {
                        let mark = if plan.narrow { 24.0 } else { 28.0 };
                        ui.allocate_exact_size(vec2(mark, mark), egui::Sense::hover());
                        if !plan.narrow {
                            ui.label("Saccade");
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.allocate_exact_size(vec2(70.0, 30.0), egui::Sense::hover());
                            for _ in 0..4 {
                                ui.allocate_exact_size(vec2(30.0, 30.0), egui::Sense::hover());
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        let _ = egui::ComboBox::from_id_salt("m")
                            .width(104.0)
                            .selected_text("Automatic")
                            .show_ui(ui, |ui| ui.label("mode"));
                        let model_w = ui.available_width().min(340.0);
                        let _ = egui::ComboBox::from_id_salt("mod")
                            .width(model_w)
                            .selected_text("nemotron3.5-bolt-dflash:e4b")
                            .show_ui(ui, |ui| ui.label("model"));
                    });
                    if plan.show_status {
                        ui.label("stop · prompt 986 tok · answer 7 tok · 13.5 tok/s");
                    }
                }
                if !plan.tight {
                    ui.separator();
                }
            });
        let composer = egui::Panel::bottom("composer")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(
                if plan.narrow { 8 } else { 12 },
                if plan.tight || plan.narrow { 6 } else { 10 },
            )))
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(
                        if plan.narrow { 8 } else { 12 },
                        if plan.tight || plan.narrow { 8 } else { 10 },
                    ))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let mut text = String::new();
                        ui.add(
                            egui::TextEdit::multiline(&mut text)
                                .hint_text("Ask about anything on screen…")
                                .desired_rows(plan.composer_rows)
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            for label in ["Send", "Screenshot", "Attach", "Paste"] {
                                let _ = ui.button(label);
                            }
                        });
                    });
                if plan.show_hints {
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        ui.label("Enter send  Shift+Enter new line");
                    });
                }
            });
        let central = egui::CentralPanel::default()
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(
                if plan.narrow { 10 } else { 16 },
                if plan.narrow { 8 } else { 12 },
            )))
            .show(ui, |ui| {
                conversation_column(ui, 820.0, |ui| {
                    let scroll = egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for i in 0..60 {
                                ui.label(format!("Line {i} of the assistant answer"));
                            }
                        });
                    rects.conversation = scroll.inner_rect;
                });
            });
        rects = Rects {
            header: header.response.rect,
            composer: composer.response.rect,
            central: central.response.rect,
            ..rects
        };
    });
    let mut out = out;
    out.textures_delta.clear();
    out.shapes.clear();
    rects
}

/// The panel sizes persist from the previous frame, so warm the context up.
fn settled(ctx: &egui::Context, w: f32, h: f32) -> Rects {
    let mut r = frame(ctx, w, h);
    for _ in 0..3 {
        r = frame(ctx, w, h);
    }
    r
}

/// Sizes that must keep a usable conversation. Every one of these was checked
/// by hand against the real panel stack.
const SIZES: [(f32, f32); 9] = [
    (921.0, 400.0),
    (921.0, 600.0), // a tall wide window: this is where the "strip of chat" showed
    (921.0, 900.0),
    (601.0, 407.0), // the phone-shaped window from the earlier bug report
    (450.0, 347.0),
    (400.0, 330.0),
    (360.0, 640.0),
    (620.0, 740.0), // default window
    (820.0, 900.0),
];

#[test]
fn conversation_fills_panel_down_to_the_composer() {
    for (w, h) in SIZES {
        let ctx = egui::Context::default();
        let r = settled(&ctx, w, h);
        let inner_bottom = r.central.bottom()
            - if w < 420.0 { 8.0 } else { 12.0 }; // CentralPanel bottom margin
        let dead_band = inner_bottom - r.conversation.bottom();
        println!(
            "{w}x{h}: header {:.0} composer {:.0} panel {:.0} conversation {:.0}..{:.0} (h {:.0}, {:.0}%) dead band {:.0}",
            r.header.height(),
            r.composer.height(),
            r.central.height(),
            r.conversation.top(),
            r.conversation.bottom(),
            r.conversation.height(),
            r.conversation.height() / h * 100.0,
            dead_band
        );
        assert!(
            r.composer.top() >= r.central.bottom() - 1.0,
            "{w}x{h}: composer overlaps the conversation panel"
        );
        assert!(
            dead_band <= 2.0,
            "{w}x{h}: conversation stops {dead_band:.0} px short of the composer"
        );
    }
}

#[test]
fn conversation_keeps_at_least_two_fifths_of_a_phone_window() {
    for (w, h) in SIZES {
        let ctx = egui::Context::default();
        let r = settled(&ctx, w, h);
        let chat = r.conversation.height();
        let share = chat / h;
        assert!(
            r.header.height() + r.composer.height() < h,
            "{w}x{h}: chrome taller than the window"
        );
        assert!(
            share >= 0.40,
            "{w}x{h}: chat only {chat:.0} px ({:.0}%)",
            share * 100.0
        );
        assert!(chat >= 120.0, "{w}x{h}: chat only {chat:.0} px");
    }
}

#[test]
fn full_window_conversation_is_tall() {
    let ctx = egui::Context::default();
    let r = settled(&ctx, 921.0, 600.0);
    assert!(
        r.conversation.height() >= 300.0,
        "921x600: conversation only {:.0} px tall (a 64 px strip means the column is sized inside the horizontal wrapper)",
        r.conversation.height()
    );
}

#[test]
fn compact_header_is_one_row_in_a_short_window() {
    let ctx = egui::Context::default();
    let r = settled(&ctx, 601.0, 407.0);
    assert!(
        r.header.height() <= 62.0,
        "compact header should be one row, got {:.0} px",
        r.header.height()
    );
}

#[test]
fn full_window_keeps_its_two_row_header() {
    let ctx = egui::Context::default();
    let r = settled(&ctx, 620.0, 740.0);
    assert!(
        r.header.height() >= 100.0,
        "expected the full two-row header, got {:.0} px",
        r.header.height()
    );
}
