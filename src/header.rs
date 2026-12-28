//! Header selector row layout (portable so it can be tested headlessly).

use egui::Color32;

use crate::config;

#[derive(Default)]
pub struct HeaderSelection {
    pub mode: Option<config::SearchMode>,
    pub model: Option<String>,
    pub refresh_list: bool,
}

#[derive(Clone, Copy)]
pub struct HeaderSelectorLayout {
    pub mode: egui::Rect,
    pub model: egui::Rect,
    pub tps: Option<egui::Rect>,
}

impl Default for HeaderSelectorLayout {
    fn default() -> Self {
        Self { mode: egui::Rect::NOTHING, model: egui::Rect::NOTHING, tps: None }
    }
}

pub fn small_text_width(ui: &egui::Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Small.resolve(ui.style());
    ui.ctx()
        .fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font, Color32::WHITE).size().x)
}

/// Shorten `text` with an ellipsis until it fits `max_width` in `font_id`.
pub fn truncate_text_to_width(ui: &egui::Ui, text: &str, font_id: &egui::FontId, max_width: f32) -> String {
    let measure = |s: &str| {
        ui.ctx()
            .fonts_mut(|f| f.layout_no_wrap(s.to_owned(), font_id.clone(), Color32::WHITE).size().x)
    };
    if max_width <= 0.0 {
        return String::new();
    }
    if measure(text) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut best = String::new();
    for n in 1..=chars.len() {
        let mut candidate: String = chars[..n].iter().collect();
        candidate.push('…');
        if measure(&candidate) > max_width {
            break;
        }
        best = candidate;
    }
    if best.is_empty() { "…".to_owned() } else { best }
}

/// Second header row: mode, model selector, and (when there is room) the TPS
/// marker. The combo boxes are measured from real font widths so the selected
/// text cannot widen them past their allotted space and overlap neighbors.
pub fn header_selector_row(
    ui: &mut egui::Ui,
    mode: config::SearchMode,
    current_model: &str,
    models: &[String],
    models_loading: bool,
    models_error: Option<&str>,
    tps: Option<&str>,
    busy: bool,
) -> (HeaderSelection, HeaderSelectorLayout) {
    let mut selection = HeaderSelection::default();
    let mut layout = HeaderSelectorLayout::default();

    let spacing = ui.spacing().item_spacing.x;
    let avail = ui.available_width().max(0.0);
    let mode_w = 104.0_f32;
    let min_model_w = 140.0_f32;
    let tps_width = tps.map(|t| small_text_width(ui, t));
    let show_tps = matches!(
        tps_width,
        Some(w) if avail >= mode_w + spacing + min_model_w + spacing + w
    );
    let reserve = if show_tps { tps_width.unwrap_or(0.0) + spacing } else { 0.0 };
    let left_w = (avail - reserve).max(0.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = spacing;
        ui.allocate_ui_with_layout(
            egui::vec2(left_w, 28.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_width(left_w);
                let mut mode_value = mode;
                let mode_resp = egui::ComboBox::from_id_salt("quick-mode")
                    .width(mode_w)
                    .selected_text(mode_value.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut mode_value, config::SearchMode::Offline, "Offline");
                        ui.selectable_value(&mut mode_value, config::SearchMode::Automatic, "Automatic");
                        ui.selectable_value(&mut mode_value, config::SearchMode::Research, "Research");
                    });
                layout.mode = mode_resp.response.rect;
                if mode_value != mode {
                    selection.mode = Some(mode_value);
                }

                let model_w = ui.available_width().min(340.0).max(0.0);
                let font_id = egui::TextStyle::Button.resolve(ui.style());
                // Combo reserves room for its arrow and button padding.
                let shown = truncate_text_to_width(ui, current_model, &font_id, (model_w - 36.0).max(12.0));
                let model_resp = egui::ComboBox::from_id_salt("header-model")
                    .width(model_w)
                    .selected_text(shown)
                    .show_ui(ui, |ui| {
                        if models.is_empty() {
                            let msg = if models_loading {
                                "Loading models…"
                            } else {
                                "No model list from the backend"
                            };
                            ui.label(egui::RichText::new(msg).weak());
                            ui.label(egui::RichText::new(current_model).small().weak());
                        } else {
                            egui::ScrollArea::vertical()
                                .max_height(260.0)
                                .show(ui, |ui| {
                                    for m in models {
                                        if ui
                                            .selectable_label(m == current_model, m.as_str())
                                            .clicked()
                                        {
                                            selection.model = Some(m.clone());
                                        }
                                    }
                                    if !models.iter().any(|m| m == current_model) {
                                        let _ = ui.selectable_label(true, current_model);
                                    }
                                });
                        }
                        if let Some(e) = models_error {
                            ui.label(egui::RichText::new(e).small().color(Color32::from_rgb(240, 120, 100)));
                        }
                        ui.separator();
                        if ui.button("Refresh list").clicked() {
                            selection.refresh_list = true;
                        }
                    });
                layout.model = model_resp.response.rect;
            },
        );

        if show_tps {
            let text = tps.unwrap_or("");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let resp = ui
                    .label(egui::RichText::new(text).small().weak())
                    .on_hover_text(if busy {
                        "Live estimate from the answer text so far (~4 characters per token); the backend-reported speed appears when it finishes"
                    } else {
                        "Decode speed reported by FastFlowLM for the last response"
                    });
                layout.tps = Some(resp.rect);
            });
        }
    });

    (selection, layout)
}


#[cfg(test)]
mod ui_layout_tests {
    use super::*;

    fn selector_layout(width: f32, model: &str, tps: Option<&str>) -> HeaderSelectorLayout {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(width, 300.0),
            )),
            ..Default::default()
        };
        let mut captured = None;
        let mut out = ctx.run_ui(input, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(width, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    let (_selection, layout) = header_selector_row(
                        ui,
                        config::SearchMode::Automatic,
                        model,
                        &[],
                        false,
                        None,
                        tps,
                        true,
                    );
                    captured = Some(layout);
                },
            );
        });
        out.textures_delta.clear();
        captured.expect("selector row was laid out")
    }

    #[test]
    fn selector_row_never_overlaps_or_exceeds_width() {
        let model = "nemotron3.5-boosted-super-long-model-name:latest";
        for width in [288.0, 320.0, 360.0, 420.0, 520.0, 578.0, 620.0, 800.0] {
            for tps in [None, Some("18.1 tok/s"), Some("live ~123.4 tok/s")] {
                let l = selector_layout(width, model, tps);
                assert!(l.mode.left() >= -0.5, "mode starts outside at {width}: {:?}", l.mode);
                assert!(
                    l.model.left() >= l.mode.right() - 0.5,
                    "model overlaps mode at {width} ({:?} vs {:?})",
                    l.model,
                    l.mode
                );
                assert!(
                    l.model.right() <= width + 0.5,
                    "model exceeds width {width}: {:?}",
                    l.model
                );
                if let Some(t) = l.tps {
                    assert!(
                        t.left() >= l.model.right() - 0.5,
                        "tps overlaps model at {width} ({:?} vs {:?})",
                        t,
                        l.model
                    );
                    assert!(t.right() <= width + 0.5, "tps exceeds width {width}: {:?}", t);
                }
            }
        }
    }

    #[test]
    fn model_label_is_ellipsized_to_its_combo_width() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(400.0, 200.0),
            )),
            ..Default::default()
        };
        let mut checked = false;
        let mut out = ctx.run_ui(input, |ui| {
            let font = egui::TextStyle::Button.resolve(ui.style());
            let full = "nemotron3.5-boosted-super-long-model-name:latest";
            let max = 96.0;
            let shown = truncate_text_to_width(ui, full, &font, max);
            let w = ui
                .ctx()
                .fonts_mut(|f| f.layout_no_wrap(shown.clone(), font, Color32::WHITE).size().x);
            assert!(shown.ends_with('…'), "not ellipsized: {shown:?}");
            assert!(full.starts_with(shown.trim_end_matches('…')));
            assert!(w <= max, "shown width {w} > {max}: {shown:?}");
            checked = true;
        });
        out.textures_delta.clear();
        assert!(checked);
    }
}
