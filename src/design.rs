//! Shadcn/ui-inspired design tokens and pure-egui components.
//!
//! Saccade's desktop UI is written entirely in Rust on egui/eframe. This module
//! gives it the same visual grammar as shadcn/ui: a neutral zinc palette with
//! paired light/dark tokens, crisp one-pixel borders, 8–10 px radii, quiet
//! surfaces, muted secondary text, and a small set of reusable primitives
//! (buttons, badges, cards, tabs, switches, separators, alerts and the dialog
//! frame). Nothing here loads HTML, CSS or JavaScript; every widget is painted
//! by egui from these tokens.

use std::sync::Arc;

use egui::epaint::Shadow;
use egui::{
    Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    InnerResponse, Margin, Response, RichText, Sense, Stroke, StrokeKind, TextStyle, Theme,
    ThemePreference, Ui,
};

/// Named font families registered by [`install_fonts`]. They always have the
/// default proportional font as fallback, so headless tests and non-Windows
/// builds stay functional.
const FAMILY_SEMIBOLD: &str = "saccade-semibold";
const FAMILY_BOLD: &str = "saccade-bold";

pub const RADIUS_SM: u8 = 6;
pub const RADIUS_MD: u8 = 8;
pub const RADIUS_LG: u8 = 10;
pub const RADIUS_XL: u8 = 14;
pub const RADIUS_PILL: u8 = 255;

/// Shadcn-style zinc tokens for one color mode. Hex values are sRGB
/// approximations of shadcn's OKLCH default theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub dark: bool,
    pub background: Color32,
    pub foreground: Color32,
    pub card: Color32,
    pub card_foreground: Color32,
    pub popover: Color32,
    pub popover_foreground: Color32,
    pub primary: Color32,
    pub primary_foreground: Color32,
    pub primary_hover: Color32,
    pub secondary: Color32,
    pub secondary_foreground: Color32,
    pub secondary_hover: Color32,
    pub muted: Color32,
    pub muted_foreground: Color32,
    pub accent: Color32,
    pub accent_foreground: Color32,
    pub accent_hover: Color32,
    pub destructive: Color32,
    pub destructive_foreground: Color32,
    pub destructive_hover: Color32,
    pub border: Color32,
    pub input: Color32,
    pub input_bg: Color32,
    pub ring: Color32,
    pub selection: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub info: Color32,
}

impl Palette {
    pub fn for_dark(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                background: hex(0x09090b),
                foreground: hex(0xfafafa),
                card: hex(0x18181b),
                card_foreground: hex(0xfafafa),
                popover: hex(0x18181b),
                popover_foreground: hex(0xfafafa),
                primary: hex(0xfafafa),
                primary_foreground: hex(0x18181b),
                primary_hover: hex(0xe4e4e7),
                secondary: hex(0x27272a),
                secondary_foreground: hex(0xfafafa),
                secondary_hover: hex(0x3f3f46),
                muted: hex(0x27272a),
                muted_foreground: hex(0xa1a1aa),
                accent: hex(0x27272a),
                accent_foreground: hex(0xfafafa),
                accent_hover: hex(0x3f3f46),
                destructive: hex(0xdc2626),
                destructive_foreground: hex(0xfafafa),
                destructive_hover: hex(0xb91c1c),
                border: hex(0x27272a),
                input: hex(0x3f3f46),
                input_bg: hex(0x0c0c0e),
                ring: hex(0xa1a1aa),
                selection: hex(0x3f3f46),
                success: hex(0x4ade80),
                warning: hex(0xfbbf24),
                info: hex(0x60a5fa),
            }
        } else {
            Self {
                dark,
                background: hex(0xffffff),
                foreground: hex(0x09090b),
                card: hex(0xffffff),
                card_foreground: hex(0x09090b),
                popover: hex(0xffffff),
                popover_foreground: hex(0x09090b),
                primary: hex(0x18181b),
                primary_foreground: hex(0xfafafa),
                primary_hover: hex(0x27272a),
                secondary: hex(0xf4f4f5),
                secondary_foreground: hex(0x18181b),
                secondary_hover: hex(0xe4e4e7),
                muted: hex(0xf4f4f5),
                muted_foreground: hex(0x71717a),
                accent: hex(0xf4f4f5),
                accent_foreground: hex(0x18181b),
                accent_hover: hex(0xe4e4e7),
                destructive: hex(0xdc2626),
                destructive_foreground: hex(0xfafafa),
                destructive_hover: hex(0xb91c1c),
                border: hex(0xe4e4e7),
                input: hex(0xd4d4d8),
                input_bg: hex(0xffffff),
                ring: hex(0x71717a),
                selection: hex(0xd4d4d8),
                success: hex(0x15803d),
                warning: hex(0xb45309),
                info: hex(0x1d4ed8),
            }
        }
    }

    pub fn of(ctx: &Context) -> Self {
        Self::for_dark(ctx.theme() == Theme::Dark)
    }
}

pub const fn hex(rgb: u32) -> Color32 {
    Color32::from_rgb(
        ((rgb >> 16) & 0xff) as u8,
        ((rgb >> 8) & 0xff) as u8,
        (rgb & 0xff) as u8,
    )
}

pub fn alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(
        lerp(a.r(), b.r()),
        lerp(a.g(), b.g()),
        lerp(a.b(), b.b()),
        lerp(a.a(), b.a()),
    )
}

pub fn regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(Arc::from(FAMILY_SEMIBOLD)))
}

pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(Arc::from(FAMILY_BOLD)))
}

pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

/// Install optional native Windows UI fonts (Segoe UI regular/semibold/bold)
/// ahead of egui's built-in fallbacks. Loading is best-effort: if a file is
/// absent the family simply falls back to the bundled proportional font.
pub fn install_fonts(ctx: &Context) {
    let installed_id = egui::Id::unique("saccade-design-fonts-installed");
    if ctx.data(|d| d.get_temp::<bool>(installed_id).unwrap_or(false)) {
        return;
    }
    let mut fonts = FontDefinitions::default();
    let default_prop = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    #[cfg(windows)]
    let mut loaded: Vec<(&'static str, Vec<u8>)> = Vec::new();
    #[cfg(windows)]
    {
        let dir = std::path::PathBuf::from(
            std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string()),
        )
        .join("Fonts");
        for (file, key) in [
            ("segoeui.ttf", "saccade-sans"),
            ("seguisb.ttf", "saccade-sans-semibold"),
            ("segoeuib.ttf", "saccade-sans-bold"),
            ("consola.ttf", "saccade-mono"),
        ] {
            if let Ok(bytes) = std::fs::read(dir.join(file)) {
                loaded.push((key, bytes));
            }
        }
    }
    #[cfg(not(windows))]
    let loaded: Vec<(&'static str, Vec<u8>)> = Vec::new();

    let mut regular_key: Option<String> = None;
    let mut semibold_key: Option<String> = None;
    let mut bold_key: Option<String> = None;
    let mut mono_key: Option<String> = None;
    for (key, bytes) in loaded {
        let key_string = key.to_string();
        match key {
            "saccade-sans" => regular_key = Some(key_string.clone()),
            "saccade-sans-semibold" => semibold_key = Some(key_string.clone()),
            "saccade-sans-bold" => bold_key = Some(key_string.clone()),
            "saccade-mono" => mono_key = Some(key_string.clone()),
            _ => {}
        }
        fonts
            .font_data
            .insert(key_string, Arc::new(FontData::from_owned(bytes)));
    }

    if let Some(key) = &regular_key {
        let mut family = vec![key.clone()];
        family.extend(default_prop.iter().cloned());
        fonts.families.insert(FontFamily::Proportional, family);
    }
    if let Some(key) = &mono_key {
        let mut family = vec![key.clone()];
        if let Some(default_mono) = fonts.families.get(&FontFamily::Monospace) {
            family.extend(default_mono.iter().cloned());
        }
        fonts.families.insert(FontFamily::Monospace, family);
    }
    let mut semibold_family = Vec::new();
    if let Some(key) = &semibold_key {
        semibold_family.push(key.clone());
    }
    semibold_family.extend(default_prop.iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name(Arc::from(FAMILY_SEMIBOLD)), semibold_family);

    let mut bold_family = Vec::new();
    if let Some(key) = &bold_key {
        bold_family.push(key.clone());
    }
    if let Some(key) = &semibold_key {
        bold_family.push(key.clone());
    }
    bold_family.extend(default_prop.iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name(Arc::from(FAMILY_BOLD)), bold_family);

    ctx.set_fonts(fonts);
    ctx.data_mut(|d| d.insert_temp(installed_id, true));
}

/// Apply the shadcn-inspired light and dark styles, then select the requested
/// theme preference (including System).
pub fn apply_theme(ctx: &Context, theme: ThemePreference) {
    install_fonts(ctx);
    ctx.set_style_of(Theme::Dark, style_for(true));
    ctx.set_style_of(Theme::Light, style_for(false));
    ctx.set_theme(theme);
}

fn style_for(dark: bool) -> egui::Style {
    let p = Palette::for_dark(dark);
    let mut style = egui::Style::default();
    style.visuals = visuals(&p);
    style.text_styles = [
        (TextStyle::Small, regular(11.5)),
        (TextStyle::Body, regular(13.5)),
        (TextStyle::Button, regular(13.0)),
        (TextStyle::Heading, semibold(17.0)),
        (TextStyle::Monospace, mono(12.5)),
    ]
    .into();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(11.0, 5.5);
    style.spacing.menu_margin = Margin::same(8);
    style.spacing.window_margin = Margin::same(16);
    style.spacing.indent = 16.0;
    style.spacing.interact_size = egui::vec2(38.0, 32.0);
    style.spacing.icon_width = 16.0;
    style.spacing.icon_width_inner = 10.0;
    style.spacing.icon_spacing = 6.0;
    style.spacing.combo_width = 104.0;
    style.spacing.tooltip_width = 320.0;
    style.spacing.scroll.floating = true;
    style.spacing.scroll.bar_width = 8.0;
    style.spacing.scroll.handle_min_length = 28.0;
    style.spacing.scroll.bar_inner_margin = 4.0;
    style.spacing.scroll.bar_outer_margin = 2.0;
    style.animation_time = 0.10;
    style
}

fn visuals(p: &Palette) -> egui::Visuals {
    let mut v = if p.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.dark_mode = p.dark;
    v.override_text_color = Some(p.foreground);
    v.weak_text_color = Some(p.muted_foreground);
    v.panel_fill = p.background;
    v.window_fill = p.card;
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_corner_radius = CornerRadius::same(RADIUS_XL);
    v.menu_corner_radius = CornerRadius::same(RADIUS_MD);
    v.window_shadow = Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: if p.dark {
            Color32::from_black_alpha(90)
        } else {
            Color32::from_black_alpha(28)
        },
    };
    v.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 12,
        spread: 0,
        color: if p.dark {
            Color32::from_black_alpha(80)
        } else {
            Color32::from_black_alpha(22)
        },
    };
    v.extreme_bg_color = p.input_bg;
    v.text_edit_bg_color = Some(p.input_bg);
    v.faint_bg_color = p.muted;
    v.hyperlink_color = p.foreground;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.destructive;
    v.selection = egui::style::Selection {
        bg_fill: p.selection,
        stroke: Stroke::new(1.0, p.ring),
    };
    v.code = egui::style::CodeVisuals {
        bg_color: p.muted,
        stroke: Stroke::new(1.0, p.border),
        text_color: Some(p.foreground),
        corner_radius: CornerRadius::same(RADIUS_MD),
        margin: Margin::symmetric(8, 4),
    };
    v.widgets.noninteractive = egui::style::WidgetVisuals {
        bg_fill: p.card,
        weak_bg_fill: p.background,
        bg_stroke: Stroke::new(1.0, p.border),
        fg_stroke: Stroke::new(1.0, p.foreground),
        corner_radius: CornerRadius::same(RADIUS_MD),
        expansion: 0.0,
    };
    v.widgets.inactive = egui::style::WidgetVisuals {
        bg_fill: p.input_bg,
        weak_bg_fill: p.secondary,
        bg_stroke: Stroke::new(1.0, p.border),
        fg_stroke: Stroke::new(1.0, p.secondary_foreground),
        corner_radius: CornerRadius::same(RADIUS_MD),
        expansion: 0.0,
    };
    v.widgets.hovered = egui::style::WidgetVisuals {
        bg_fill: p.accent_hover,
        weak_bg_fill: p.accent_hover,
        bg_stroke: Stroke::new(1.0, p.border),
        fg_stroke: Stroke::new(1.0, p.accent_foreground),
        corner_radius: CornerRadius::same(RADIUS_MD),
        expansion: 0.0,
    };
    v.widgets.active = egui::style::WidgetVisuals {
        bg_fill: p.accent_hover,
        weak_bg_fill: p.accent_hover,
        bg_stroke: Stroke::new(1.0, p.ring),
        fg_stroke: Stroke::new(1.0, p.accent_foreground),
        corner_radius: CornerRadius::same(RADIUS_MD),
        expansion: 0.0,
    };
    v.widgets.open = egui::style::WidgetVisuals {
        bg_fill: p.accent,
        weak_bg_fill: p.accent,
        bg_stroke: Stroke::new(1.0, p.border),
        fg_stroke: Stroke::new(1.0, p.accent_foreground),
        corner_radius: CornerRadius::same(RADIUS_MD),
        expansion: 0.0,
    };
    v.button_frame = true;
    v.collapsing_header_frame = true;
    v.indent_has_left_vline = false;
    v.interact_cursor = Some(egui::CursorIcon::PointingHand);
    v
}

// ---------------------------------------------------------------- Surfaces

/// A bordered card on the card surface: `rounded-lg border bg-card`.
pub fn card<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    let p = Palette::of(ui.ctx());
    let available = ui.available_width();
    Frame::NONE
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            if available > 0.0 {
                ui.set_min_width((available - 30.0).max(0.0));
            }
            add_contents(ui)
        })
}

/// A quiet muted card for nested content, tool results and empty states.
pub fn muted_card<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    let p = Palette::of(ui.ctx());
    let available = ui.available_width();
    Frame::NONE
        .fill(p.muted)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            if available > 0.0 {
                ui.set_min_width((available - 26.0).max(0.0));
            }
            add_contents(ui)
        })
}

/// Dialog/modal surface: rounded-xl card with 20 px padding and a soft shadow.
pub fn dialog_frame(ui: &Ui) -> Frame {
    dialog_frame_for(ui.ctx())
}

pub fn dialog_frame_for(ctx: &Context) -> Frame {
    let p = Palette::of(ctx);
    Frame::NONE
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(RADIUS_XL))
        .inner_margin(Margin::same(20))
        .shadow(Shadow {
            offset: [0, 10],
            blur: 32,
            spread: 0,
            color: if p.dark {
                Color32::from_black_alpha(110)
            } else {
                Color32::from_black_alpha(34)
            },
        })
}

/// Clamp a preferred dialog size to the current viewport with a small margin.
/// This keeps the centered Settings/History dialogs usable in a narrow,
/// phone-like window instead of spawning wider than the screen.
pub fn dialog_size(ctx: &Context, preferred: [f32; 2]) -> [f32; 2] {
    clamp_dialog_size(preferred, ctx.content_rect().size())
}

pub fn clamp_dialog_size(preferred: [f32; 2], viewport: egui::Vec2) -> [f32; 2] {
    [
        preferred[0].min((viewport.x - 24.0).max(280.0)),
        preferred[1].min((viewport.y - 24.0).max(220.0)),
    ]
}

pub fn separator(ui: &mut Ui) {
    ui.add_space(2.0);
    let p = Palette::of(ui.ctx());
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, p.border);
    ui.add_space(2.0);
}

/// Title + optional muted description used at the top of cards and tabs.
pub fn section_header(ui: &mut Ui, title: &str, description: Option<&str>) {
    let p = Palette::of(ui.ctx());
    ui.label(RichText::new(title).font(semibold(14.5)).color(p.foreground));
    if let Some(d) = description {
        ui.add(egui::Label::new(
            RichText::new(d).font(regular(12.0)).color(p.muted_foreground),
        ).wrap());
        ui.add_space(2.0);
    }
}

// --------------------------------------------------------------- Typography

pub fn title(ui: &mut Ui, text: &str) -> Response {
    let p = Palette::of(ui.ctx());
    ui.label(RichText::new(text).font(semibold(17.0)).color(p.foreground))
}

pub fn muted(ui: &mut Ui, text: &str) -> Response {
    let p = Palette::of(ui.ctx());
    ui.label(RichText::new(text).font(regular(12.0)).color(p.muted_foreground))
}

pub fn body(ui: &mut Ui, text: &str) -> Response {
    let p = Palette::of(ui.ctx());
    ui.label(RichText::new(text).font(regular(13.5)).color(p.foreground))
}

// ------------------------------------------------------------------ Buttons

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Default,
    Secondary,
    Outline,
    Ghost,
    Destructive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonSize {
    Sm,
    Default,
}

impl ButtonSize {
    fn height(self) -> f32 {
        match self {
            ButtonSize::Sm => 28.0,
            ButtonSize::Default => 32.0,
        }
    }
    fn padding(self) -> f32 {
        match self {
            ButtonSize::Sm => 9.0,
            ButtonSize::Default => 12.0,
        }
    }
    fn font_size(self) -> f32 {
        match self {
            ButtonSize::Sm => 12.0,
            ButtonSize::Default => 13.0,
        }
    }
}

struct ButtonColors {
    bg: Color32,
    fg: Color32,
    border: Option<Color32>,
}

fn button_colors(
    p: &Palette,
    variant: ButtonVariant,
    hovered: bool,
    pressed: bool,
    enabled: bool,
) -> ButtonColors {
    let mut c = match variant {
        ButtonVariant::Default => ButtonColors {
            bg: if hovered || pressed { p.primary_hover } else { p.primary },
            fg: p.primary_foreground,
            border: None,
        },
        ButtonVariant::Secondary => ButtonColors {
            bg: if hovered || pressed { p.secondary_hover } else { p.secondary },
            fg: p.secondary_foreground,
            border: None,
        },
        ButtonVariant::Outline => ButtonColors {
            bg: if hovered || pressed { p.accent } else { p.background },
            fg: p.foreground,
            border: Some(p.border),
        },
        ButtonVariant::Ghost => ButtonColors {
            bg: if hovered || pressed { p.accent } else { Color32::TRANSPARENT },
            fg: if hovered || pressed { p.accent_foreground } else { p.foreground },
            border: None,
        },
        ButtonVariant::Destructive => ButtonColors {
            bg: if hovered || pressed { p.destructive_hover } else { p.destructive },
            fg: p.destructive_foreground,
            border: None,
        },
    };
    if pressed {
        c.bg = mix(c.bg, p.foreground, if p.dark { 0.08 } else { 0.06 });
    }
    if !enabled {
        c.bg = alpha(c.bg, if c.bg.a() == 0 { 0 } else { 96 });
        c.fg = alpha(c.fg, 110);
        c.border = c.border.map(|b| alpha(b, 110));
    }
    c
}

pub fn button(ui: &mut Ui, text: &str, variant: ButtonVariant) -> Response {
    button_sized(ui, text, variant, ButtonSize::Default, true)
}

pub fn button_sm(ui: &mut Ui, text: &str, variant: ButtonVariant) -> Response {
    button_sized(ui, text, variant, ButtonSize::Sm, true)
}

pub fn button_enabled(ui: &mut Ui, text: &str, variant: ButtonVariant, enabled: bool) -> Response {
    button_sized(ui, text, variant, ButtonSize::Default, enabled)
}

pub fn button_sm_enabled(
    ui: &mut Ui,
    text: &str,
    variant: ButtonVariant,
    enabled: bool,
) -> Response {
    button_sized(ui, text, variant, ButtonSize::Sm, enabled)
}

pub fn button_sized(
    ui: &mut Ui,
    text: &str,
    variant: ButtonVariant,
    size: ButtonSize,
    enabled: bool,
) -> Response {
    let p = Palette::of(ui.ctx());
    let font = regular(size.font_size());
    let measure_color = if enabled {
        p.foreground
    } else {
        p.muted_foreground
    };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), measure_color);
    let desired = egui::vec2(
        galley.size().x + size.padding() * 2.0,
        size.height(),
    );
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(desired, sense);
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let colors = button_colors(&p, variant, hovered, pressed, enabled);
    let painter = ui.painter();
    if colors.bg.a() > 0 {
        painter.rect_filled(rect, CornerRadius::same(RADIUS_MD), colors.bg);
    }
    if let Some(border) = colors.border {
        if border.a() > 0 {
            painter.rect_stroke(
                rect,
                CornerRadius::same(RADIUS_MD),
                Stroke::new(1.0, border),
                StrokeKind::Inside,
            );
        }
    }
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        font,
        colors.fg,
    );
    response
}

/// An icon-only ghost button (used for the header and compact row actions).
pub fn icon_button(
    ui: &mut Ui,
    size: f32,
    tip: &str,
    paint_icon: impl FnOnce(&egui::Painter, egui::Rect, Color32, Color32),
) -> Response {
    let p = Palette::of(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), Sense::click());
    let response = response.on_hover_text(tip);
    let hovered = response.hovered();
    let pressed = response.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = if pressed {
        p.accent_hover
    } else if hovered {
        p.accent
    } else {
        Color32::TRANSPARENT
    };
    let fg = if hovered || pressed {
        p.accent_foreground
    } else {
        p.muted_foreground
    };
    let painter = ui.painter();
    if bg.a() > 0 {
        painter.rect_filled(rect, CornerRadius::same(RADIUS_MD), bg);
    }
    paint_icon(painter, rect, fg, if bg.a() > 0 { bg } else { p.card });
    response
}

// ------------------------------------------------------------------- Badges

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeTone {
    Default,
    Secondary,
    Outline,
    Destructive,
    Success,
    Warning,
    Info,
}

pub fn badge(ui: &mut Ui, text: &str, tone: BadgeTone) -> Response {
    badge_with_dot(ui, text, tone, false)
}

pub fn badge_with_dot(ui: &mut Ui, text: &str, tone: BadgeTone, dot: bool) -> Response {
    let p = Palette::of(ui.ctx());
    let font = semibold(10.5);
    let (bg, fg, border) = match tone {
        BadgeTone::Default => (p.primary, p.primary_foreground, None),
        BadgeTone::Secondary => (p.secondary, p.secondary_foreground, None),
        BadgeTone::Outline => (Color32::TRANSPARENT, p.foreground, Some(p.border)),
        BadgeTone::Destructive => (alpha(p.destructive, 26), p.destructive, Some(alpha(p.destructive, 70))),
        BadgeTone::Success => (alpha(p.success, 26), p.success, Some(alpha(p.success, 60))),
        BadgeTone::Warning => (alpha(p.warning, 26), p.warning, Some(alpha(p.warning, 60))),
        BadgeTone::Info => (alpha(p.info, 26), p.info, Some(alpha(p.info, 60))),
    };
    let dot_space = if dot { 10.0 } else { 0.0 };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), fg);
    let height = 20.0;
    let desired = egui::vec2(galley.size().x + dot_space + 14.0, height);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::hover());
    let painter = ui.painter();
    if bg.a() > 0 {
        painter.rect_filled(rect, CornerRadius::same(RADIUS_PILL), bg);
    }
    if let Some(b) = border {
        painter.rect_stroke(
            rect,
            CornerRadius::same(RADIUS_PILL),
            Stroke::new(1.0, b),
            StrokeKind::Inside,
        );
    }
    let mut text_left = rect.left() + 7.0;
    if dot {
        painter.circle_filled(
            egui::pos2(text_left + 2.5, rect.center().y),
            2.5,
            fg,
        );
        text_left += dot_space;
    }
    painter.text(
        egui::pos2(text_left, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        font,
        fg,
    );
    response
}

// --------------------------------------------------------------------- Tabs

/// Shadcn TabsList/TabsTrigger: a muted pill track with a raised active tab.
/// Returns true when the selected index changed.
pub fn tabs(ui: &mut Ui, selected: &mut usize, labels: &[&str]) -> bool {
    let p = Palette::of(ui.ctx());
    let mut changed = false;
    Frame::NONE
        .fill(p.muted)
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            // Wrapped rather than clipped: four tabs overflow a phone-width window.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(2.0, 2.0);
                for (i, label) in labels.iter().enumerate() {
                    let active = *selected == i;
                    let font = if active {
                        semibold(12.5)
                    } else {
                        regular(12.5)
                    };
                    let galley = ui
                        .painter()
                        .layout_no_wrap(label.to_string(), font.clone(), p.foreground);
                    let size = egui::vec2(galley.size().x + 22.0, 28.0);
                    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
                    let hovered = response.hovered();
                    if hovered {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let painter = ui.painter();
                    if active {
                        painter.rect_filled(rect, CornerRadius::same(RADIUS_MD), p.background);
                        painter.rect_stroke(
                            rect,
                            CornerRadius::same(RADIUS_MD),
                            Stroke::new(1.0, alpha(p.border, 180)),
                            StrokeKind::Inside,
                        );
                    } else if hovered {
                        painter.rect_filled(
                            rect,
                            CornerRadius::same(RADIUS_MD),
                            alpha(p.foreground, if p.dark { 10 } else { 8 }),
                        );
                    }
                    let fg = if active { p.foreground } else { p.muted_foreground };
                    painter.text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        *label,
                        font,
                        fg,
                    );
                    if response.clicked() && *selected != i {
                        *selected = i;
                        changed = true;
                    }
                }
            });
        });
    changed
}

// ------------------------------------------------------------------- Switch

/// A shadcn Switch (pill track + round thumb) with an inline label.
/// Returns true when the value changed this frame.
pub fn switch(ui: &mut Ui, checked: &mut bool, label: &str) -> bool {
    let p = Palette::of(ui.ctx());
    let font = regular(13.0);
    let label_galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), p.foreground);
    let track = egui::vec2(36.0, 20.0);
    let desired = egui::vec2(track.x + 8.0 + label_galley.size().x, 22.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let mut changed = false;
    if response.clicked() {
        *checked = !*checked;
        changed = true;
    }
    let track_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.center().y - track.y / 2.0),
        track,
    );
    let painter = ui.painter();
    let fill = if *checked {
        if hovered { p.primary_hover } else { p.primary }
    } else if hovered {
        p.accent_hover
    } else {
        p.input_bg
    };
    painter.rect_filled(track_rect, CornerRadius::same(10), fill);
    painter.rect_stroke(
        track_rect,
        CornerRadius::same(10),
        Stroke::new(1.0, if *checked { p.primary } else { p.input }),
        StrokeKind::Inside,
    );
    let knob_x = if *checked {
        track_rect.right() - 10.0
    } else {
        track_rect.left() + 10.0
    };
    painter.circle_filled(
        egui::pos2(knob_x, track_rect.center().y),
        7.0,
        if *checked { p.primary_foreground } else { p.foreground },
    );
    painter.text(
        egui::pos2(track_rect.right() + 8.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        if hovered { p.foreground } else { p.secondary_foreground },
    );
    changed
}

// -------------------------------------------------------------------- Alert

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertTone {
    Info,
    Warning,
    Destructive,
    Success,
}

/// Paint the alert badge glyph as vectors (no symbol-font dependency).
fn paint_alert_glyph(painter: &egui::Painter, c: egui::Pos2, tone: AlertTone, color: Color32) {
    match tone {
        AlertTone::Info => {
            painter.circle_filled(egui::pos2(c.x, c.y - 2.1), 0.9, color);
            painter.line_segment(
                [
                    egui::pos2(c.x, c.y - 0.4),
                    egui::pos2(c.x, c.y + 2.3),
                ],
                Stroke::new(1.6, color),
            );
        }
        AlertTone::Warning | AlertTone::Destructive => {
            painter.add(egui::Shape::closed_line(
                vec![
                    egui::pos2(c.x, c.y - 3.5),
                    egui::pos2(c.x + 3.8, c.y + 2.7),
                    egui::pos2(c.x - 3.8, c.y + 2.7),
                ],
                Stroke::new(1.4, color),
            ));
            painter.line_segment(
                [
                    egui::pos2(c.x, c.y - 1.3),
                    egui::pos2(c.x, c.y + 0.8),
                ],
                Stroke::new(1.5, color),
            );
            painter.circle_filled(egui::pos2(c.x, c.y + 1.85), 0.75, color);
        }
        AlertTone::Success => {
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x - 3.4, c.y + 0.2),
                    egui::pos2(c.x - 1.0, c.y + 2.6),
                    egui::pos2(c.x + 3.5, c.y - 2.6),
                ],
                Stroke::new(1.7, color),
            ));
        }
    }
}

/// A compact inline alert: tinted bordered card with a colored glyph badge,
/// title and optional description. Returns the inner response of its content.
pub fn alert(ui: &mut Ui, tone: AlertTone, title: &str, description: Option<&str>) {
    let p = Palette::of(ui.ctx());
    let accent = match tone {
        AlertTone::Info => p.info,
        AlertTone::Warning => p.warning,
        AlertTone::Destructive => p.destructive,
        AlertTone::Success => p.success,
    };
    let available = ui.available_width();
    Frame::NONE
        .fill(alpha(accent, if p.dark { 22 } else { 14 }))
        .stroke(Stroke::new(1.0, alpha(accent, 90)))
        .corner_radius(CornerRadius::same(RADIUS_MD))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            if available > 0.0 {
                ui.set_min_width((available - 22.0).max(0.0));
            }
            ui.horizontal(|ui| {
                let (dot_rect, _) =
                    ui.allocate_exact_size(egui::vec2(18.0, 18.0), Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 7.0, alpha(accent, 46));
                paint_alert_glyph(ui.painter(), dot_rect.center(), tone, accent);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(title)
                            .font(semibold(12.5))
                            .color(if p.dark { p.foreground } else { p.foreground }),
                    );
                    if let Some(d) = description {
                        ui.add(
                            egui::Label::new(
                                RichText::new(d)
                                    .font(regular(11.5))
                                    .color(p.muted_foreground),
                            )
                            .wrap(),
                        );
                    }
                });
            });
        });
}

// ---------------------------------------------------------------------- Kbd

/// A shadcn Kbd keycap, used for shortcut hints.
pub fn kbd(ui: &mut Ui, text: &str) -> Response {
    let p = Palette::of(ui.ctx());
    let font = regular(10.5);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), p.muted_foreground);
    let desired = egui::vec2(galley.size().x + 10.0, 18.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(5), p.muted);
    painter.rect_stroke(
        rect,
        CornerRadius::same(5),
        Stroke::new(1.0, p.border),
        StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        font,
        p.muted_foreground,
    );
    response
}

// --------------------------------------------------------------------- Tests

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(v: u8) -> f32 {
        let v = v as f32 / 255.0;
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    fn luminance(c: Color32) -> f32 {
        0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (l1, l2) = (luminance(a), luminance(b));
        let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn palettes_keep_text_and_control_pairs_accessible() {
        for dark in [false, true] {
            let p = Palette::for_dark(dark);
            let pairs = [
                ("foreground/background", p.foreground, p.background),
                ("foreground/card", p.foreground, p.card),
                ("muted-fg/background", p.muted_foreground, p.background),
                ("muted-fg/card", p.muted_foreground, p.card),
                ("primary-fg/primary", p.primary_foreground, p.primary),
                ("secondary-fg/secondary", p.secondary_foreground, p.secondary),
                ("destructive-fg/destructive", p.destructive_foreground, p.destructive),
                ("ring/background", p.ring, p.background),
                ("ring/card", p.ring, p.card),
            ];
            for (name, fg, bg) in pairs {
                let ratio = contrast(fg, bg);
                let floor = if name.starts_with("ring/") { 3.0 } else { 4.5 };
                assert!(
                    ratio >= floor,
                    "{} dark={} contrast {:.2} < {:.1}",
                    name,
                    dark,
                    ratio,
                    floor
                );
            }
        }
    }

    #[test]
    fn palette_modes_are_paired_and_distinct() {
        let light = Palette::for_dark(false);
        let dark = Palette::for_dark(true);
        assert_ne!(light.background, dark.background);
        assert_ne!(light.foreground, dark.foreground);
        assert!(luminance(light.background) > luminance(dark.background));
        assert!(luminance(light.foreground) < luminance(dark.foreground));
    }

    #[test]
    fn apply_theme_configures_styles_for_both_modes() {
        let ctx = Context::default();
        apply_theme(&ctx, ThemePreference::Dark);
        assert_eq!(ctx.theme(), Theme::Dark);
        let style = ctx.style_of(Theme::Dark);
        assert_eq!(style.visuals.window_corner_radius, CornerRadius::same(RADIUS_XL));
        assert_eq!(
            style.text_styles.get(&TextStyle::Body).unwrap().size,
            13.5
        );

        apply_theme(&ctx, ThemePreference::Light);
        assert_eq!(ctx.theme(), Theme::Light);
        assert_eq!(
            ctx.style_of(Theme::Light).visuals.window_fill,
            Palette::for_dark(false).card
        );
    }

    #[test]
    fn dialog_sizes_clamp_to_phone_like_viewports() {
        let preferred = [680.0, 640.0];
        assert_eq!(clamp_dialog_size(preferred, egui::vec2(360.0, 800.0)), [336.0, 640.0]);
        assert_eq!(clamp_dialog_size(preferred, egui::vec2(320.0, 480.0)), [296.0, 456.0]);
        assert_eq!(clamp_dialog_size(preferred, egui::vec2(1200.0, 900.0)), preferred);
        // Very small viewports stay at a usable minimum rather than collapsing.
        assert_eq!(clamp_dialog_size([480.0, 560.0], egui::vec2(200.0, 200.0)), [280.0, 220.0]);
    }

    #[test]
    fn widgets_respond_without_panicking_under_headless_context() {
        let ctx = Context::default();
        apply_theme(&ctx, ThemePreference::Dark);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(520.0, 600.0),
            )),
            ..Default::default()
        };
        let mut clicked = false;
        let mut tab = 0usize;
        let mut switch_val = false;
        let mut response = None;
        let mut out = ctx.run_ui(input, |ui| {
            let b = button(ui, "Save", ButtonVariant::Default);
            clicked = b.clicked();
            response = Some(b.rect);
            button_sm(ui, "Cancel", ButtonVariant::Outline);
            button_enabled(ui, "Disabled", ButtonVariant::Secondary, false);
            badge(ui, "ready", BadgeTone::Success);
            badge_with_dot(ui, "escalated", BadgeTone::Info, true);
            tabs(ui, &mut tab, &["Backends", "Interface", "Advanced"]);
            if switch(ui, &mut switch_val, "Auto update") {
                clicked = true;
            }
            separator(ui);
            alert(ui, AlertTone::Warning, "Heads up", Some("compact description"));
            kbd(ui, "Ctrl+K");
            card(ui, |ui| {
                section_header(ui, "Card title", Some("Card description"));
                ui.label("body");
            });
            muted_card(ui, |ui| {
                ui.label("muted body");
            });
        });
        out.textures_delta.clear();
        assert!(!clicked);
        assert!(response.is_some());
    }
}
