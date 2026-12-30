//! Saccade's brand mark: an eye inside a rounded tile, painted as vectors so
//! it never depends on a font being present. The same geometry is rasterized
//! into RGBA for the window/taskbar and tray icons.

use egui::{Color32, CornerRadius, Pos2, Rect, Shape, Stroke};

/// Eye geometry in tile units, where 1.0 is half the tile width.
const EYE_HALF_WIDTH: f32 = 0.62;
const EYE_HALF_HEIGHT: f32 = 0.33;
const EYE_STROKE: f32 = 0.115;
const PUPIL_RADIUS: f32 = 0.185;

/// Corner radius of the tile as a fraction of its width.
const TILE_RADIUS_FRACTION: f32 = 0.21;

/// Colors used by the standalone app icon (taskbar / tray).
pub const ICON_TILE_RGB: [u8; 3] = [0x18, 0x18, 0x1b];
pub const ICON_INK_RGB: [u8; 3] = [0xfa, 0xfa, 0xfa];

#[derive(Clone, Copy)]
struct EyeGeometry {
    radius: f32,
    offset: f32,
    theta: f32,
}

fn eye_geometry() -> EyeGeometry {
    let a = EYE_HALF_WIDTH;
    let h = EYE_HALF_HEIGHT;
    let radius = (a * a + h * h) / (2.0 * h);
    let offset = radius - h;
    let theta = (a / radius).clamp(-1.0, 1.0).asin();
    EyeGeometry {
        radius,
        offset,
        theta,
    }
}

/// Sample the upper and lower eyelid arcs as points in tile units.
fn eye_lid_points() -> (Vec<[f32; 2]>, Vec<[f32; 2]>) {
    let g = eye_geometry();
    let steps = 40;
    let mut upper = Vec::with_capacity(steps + 1);
    let mut lower = Vec::with_capacity(steps + 1);
    for k in 0..=steps {
        let t = k as f32 / steps as f32;
        let a_up = -std::f32::consts::FRAC_PI_2 - g.theta + 2.0 * g.theta * t;
        upper.push([
            g.radius * a_up.cos(),
            g.offset + g.radius * a_up.sin(),
        ]);
        let a_lo = std::f32::consts::FRAC_PI_2 + g.theta - 2.0 * g.theta * t;
        lower.push([
            g.radius * a_lo.cos(),
            -g.offset + g.radius * a_lo.sin(),
        ]);
    }
    (upper, lower)
}

fn tile_radius_px(width: f32) -> f32 {
    (width * TILE_RADIUS_FRACTION).round().clamp(3.0, 20.0)
}

fn dist_to_segment(px: f32, py: f32, a: [f32; 2], b: [f32; 2]) -> f32 {
    let vx = b[0] - a[0];
    let vy = b[1] - a[1];
    let len2 = vx * vx + vy * vy;
    let t = if len2 <= f32::EPSILON {
        0.0
    } else {
        (((px - a[0]) * vx + (py - a[1]) * vy) / len2).clamp(0.0, 1.0)
    };
    let dx = px - (a[0] + t * vx);
    let dy = py - (a[1] + t * vy);
    (dx * dx + dy * dy).sqrt()
}

fn glyph_covers(
    x: f32,
    y: f32,
    upper: &[[f32; 2]],
    lower: &[[f32; 2]],
) -> bool {
    if (x * x + y * y).sqrt() <= PUPIL_RADIUS {
        return true;
    }
    let half = EYE_STROKE * 0.5;
    for pts in [upper, lower] {
        for pair in pts.windows(2) {
            if dist_to_segment(x, y, pair[0], pair[1]) <= half {
                return true;
            }
        }
    }
    false
}

/// Paint the brand tile into `rect`: rounded square in `bg`, eye in `fg`.
pub fn paint_mark(painter: &egui::Painter, rect: Rect, bg: Color32, fg: Color32) {
    let radius = tile_radius_px(rect.width()) as u8;
    painter.rect_filled(rect, CornerRadius::same(radius), bg);

    let c = rect.center();
    let scale = rect.width() * 0.5;
    let stroke = Stroke::new((EYE_STROKE * scale).max(1.25), fg);
    let (upper, lower) = eye_lid_points();
    let to_screen = |p: &[f32; 2]| -> Pos2 {
        egui::pos2(c.x + p[0] * scale, c.y + p[1] * scale)
    };
    painter.add(Shape::line(
        upper.iter().map(to_screen).collect::<Vec<_>>(),
        stroke,
    ));
    painter.add(Shape::line(
        lower.iter().map(to_screen).collect::<Vec<_>>(),
        stroke,
    ));
    painter.circle_filled(c, PUPIL_RADIUS * scale, fg);
}

/// Rasterize the mark into straight-alpha RGBA pixels (`size * size * 4`).
/// Used for the window icon and the Windows tray icon.
pub fn icon_rgba(size: u32) -> Vec<u8> {
    let n = size.max(8);
    let half = n as f32 * 0.5;
    let radius_n = tile_radius_px(n as f32) / half;
    let (upper, lower) = eye_lid_points();
    let mut out = vec![0u8; (n * n * 4) as usize];

    // 4x4 supersampling keeps small icon sizes smooth.
    const SS: u32 = 4;
    let samples = (SS * SS) as f32;
    for py in 0..n {
        for px in 0..n {
            let mut sum_r = 0.0f32;
            let mut sum_g = 0.0f32;
            let mut sum_b = 0.0f32;
            let mut sum_a = 0.0f32;
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = ((px as f32 + (sx as f32 + 0.5) / SS as f32) / n as f32) * 2.0 - 1.0;
                    let y = ((py as f32 + (sy as f32 + 0.5) / SS as f32) / n as f32) * 2.0 - 1.0;
                    let dx = (x.abs() - (1.0 - radius_n)).max(0.0);
                    let dy = (y.abs() - (1.0 - radius_n)).max(0.0);
                    if (dx * dx + dy * dy).sqrt() > radius_n {
                        continue; // transparent outside the rounded tile
                    }
                    let rgb = if glyph_covers(x, y, &upper, &lower) {
                        ICON_INK_RGB
                    } else {
                        ICON_TILE_RGB
                    };
                    sum_r += rgb[0] as f32;
                    sum_g += rgb[1] as f32;
                    sum_b += rgb[2] as f32;
                    sum_a += 1.0;
                }
            }
            let idx = ((py * n + px) * 4) as usize;
            if sum_a > 0.0 {
                out[idx] = (sum_r / sum_a).round() as u8;
                out[idx + 1] = (sum_g / sum_a).round() as u8;
                out[idx + 2] = (sum_b / sum_a).round() as u8;
                out[idx + 3] = ((sum_a / samples) * 255.0).round() as u8;
            }
        }
    }
    out
}

/// An egui [`IconData`] of the mark, for the window and taskbar icon.
pub fn icon_data(size: u32) -> egui::IconData {
    let size = size.max(16) & !3;
    egui::IconData {
        rgba: icon_rgba(size),
        width: size,
        height: size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_at(rgba: &[u8], size: u32, px: u32, py: u32) -> [u8; 4] {
        let idx = ((py * size + px) * 4) as usize;
        [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
    }

    #[test]
    fn icon_has_expected_buffer_and_transparent_corners() {
        for size in [16u32, 32, 64] {
            let rgba = icon_rgba(size);
            assert_eq!(rgba.len(), (size * size * 4) as usize);
            let corner = pixel_at(&rgba, size, 0, 0);
            assert_eq!(corner[3], 0, "corner of a {size}px icon must be transparent");
        }
    }

    #[test]
    fn icon_paints_tile_and_eye_colors() {
        let size = 64u32;
        let rgba = icon_rgba(size);
        // Center pixel is the pupil (ink).
        let center = pixel_at(&rgba, size, size / 2, size / 2);
        assert_eq!(center, [ICON_INK_RGB[0], ICON_INK_RGB[1], ICON_INK_RGB[2], 255]);
        // A pixel inside the tile but clear of the eye (x, y ~ 0.45) is tile color.
        let px = (size as f32 * 0.725) as u32;
        let py = px;
        let tile_px = pixel_at(&rgba, size, px, py);
        assert_eq!(tile_px[3], 255);
        assert_eq!(tile_px[0], ICON_TILE_RGB[0]);
        assert_eq!(tile_px[1], ICON_TILE_RGB[1]);
        assert_eq!(tile_px[2], ICON_TILE_RGB[2]);
    }

    #[test]
    fn icon_data_matches_requested_size() {
        let data = icon_data(64);
        assert_eq!(data.width, 64);
        assert_eq!(data.height, 64);
        assert_eq!(data.rgba.len(), 64 * 64 * 4);
    }

    #[test]
    fn eye_geometry_stays_within_the_tile() {
        let (upper, lower) = eye_lid_points();
        let max_x = upper
            .iter()
            .chain(lower.iter())
            .map(|p| p[0].abs())
            .fold(0.0f32, f32::max);
        let max_y = upper
            .iter()
            .chain(lower.iter())
            .map(|p| p[1].abs())
            .fold(0.0f32, f32::max);
        assert!(max_x <= 0.65, "eye too wide: {max_x}");
        assert!(max_y <= 0.36, "eye too tall: {max_y}");
        // Endpoints of both lids should meet near the eye corners.
        let first_u = upper[0];
        let first_l = lower[0];
        assert!(first_u[0] < 0.0 && first_l[0] < 0.0);
        assert!((first_u[1] - first_l[1]).abs() < 0.02);
    }

    #[test]
    fn mark_paints_without_panicking_headlessly() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(320.0, 320.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
            let p = crate::design::Palette::of(ui.ctx());
            paint_mark(ui.painter(), rect, p.primary, p.primary_foreground);
            let (big, _) = ui.allocate_exact_size(egui::vec2(96.0, 96.0), egui::Sense::hover());
            paint_mark(ui.painter(), big, p.primary, p.primary_foreground);
        });
        out.textures_delta.clear();
    }
}
