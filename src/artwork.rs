use std::f32::consts::PI;
use std::sync::Arc;

use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, IconData, Pos2, Rect, Shape, Stroke, StrokeKind,
    TextureHandle, TextureOptions,
};

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon_256.png");

/// Loads the embedded 256×256 transparent PNG app icon for native window titlebars & taskbar.
pub fn load_app_icon() -> Arc<IconData> {
    match image::load_from_memory(APP_ICON_PNG) {
        Ok(img) => {
            let rgba = img.to_rgba8();
            let (width, height) = rgba.dimensions();
            Arc::new(IconData {
                rgba: rgba.into_raw(),
                width,
                height,
            })
        }
        Err(_) => Arc::new(IconData::default()),
    }
}

/// Generates a crisp procedural Windows-11-inspired layered cobalt bloom ribbon texture
/// once on startup for Remote PC cards.
pub fn create_pc_card_texture(ctx: &egui::Context) -> TextureHandle {
    const W: usize = 360;
    const H: usize = 200;
    let mut pixels = vec![0u8; W * H * 4];

    for y in 0..H {
        let ny = y as f32 / H as f32;
        for x in 0..W {
            let nx = x as f32 / W as f32;

            // Deep midnight navy canvas (#071326 -> #0C2147)
            let mut r = 7.0 + ny * 8.0 + (1.0 - (nx - 0.52).abs()) * 10.0;
            let mut g = 18.0 + ny * 18.0 + (1.0 - (nx - 0.52).abs()) * 16.0;
            let mut b = 42.0 + ny * 34.0 + (1.0 - (nx - 0.52).abs()) * 38.0;

            // Layered flowing bloom ribbons matching Windows App PC cards
            let layers: &[(f32, f32, f32, f32, [f32; 3])] = &[
                // Back wide deep-blue ribbon
                (0.54, 0.72, 0.50, 0.24, [18.0, 82.0, 210.0]),
                // Mid sweeping royal-blue petal
                (0.46, 0.44, 0.42, 0.22, [28.0, 114.0, 245.0]),
                // Upper right bright azure fold
                (0.62, 0.28, 0.36, 0.18, [54.0, 152.0, 255.0]),
                // Front center luminous sky-blue fold
                (0.50, 0.60, 0.30, 0.16, [88.0, 184.0, 255.0]),
            ];

            for &(cx, cy, rx, ry, col) in layers {
                // Organic curved wave displacement
                let wave = ((nx - cx) * 4.2 + (ny - cy) * 2.6).sin() * 0.085;
                let dx = (nx - cx) / rx;
                let dy = (ny - cy + wave) / ry;
                let dist = (dx * dx + dy * dy).sqrt();

                if dist < 1.0 {
                    // Smooth falloff with subtle folded-petal rim highlight
                    let t = 1.0 - dist;
                    let rim = (1.0 - (dist - 0.72).abs() / 0.28).clamp(0.0, 1.0);
                    let shade = (0.45 + 0.55 * (1.0 - ny * 0.6)) + rim * 0.22;
                    let alpha = (t * 1.45).clamp(0.0, 0.92);

                    let lr = (col[0] * shade).min(255.0);
                    let lg = (col[1] * shade).min(255.0);
                    let lb = (col[2] * shade).min(255.0);

                    r = r * (1.0 - alpha) + lr * alpha;
                    g = g * (1.0 - alpha) + lg * alpha;
                    b = b * (1.0 - alpha) + lb * alpha;
                }
            }

            // Subtle dark vignette at bottom edge for card footer legibility
            let bottom_fade = ((ny - 0.72) / 0.28).clamp(0.0, 1.0);
            let vig = 1.0 - bottom_fade * 0.32;

            let idx = (y * W + x) * 4;
            pixels[idx] = (r * vig).clamp(0.0, 255.0) as u8;
            pixels[idx + 1] = (g * vig).clamp(0.0, 255.0) as u8;
            pixels[idx + 2] = (b * vig).clamp(0.0, 255.0) as u8;
            pixels[idx + 3] = 255;
        }
    }

    let image = ColorImage::from_rgba_unmultiplied([W, H], &pixels);
    ctx.load_texture("pc_card_bloom", image, TextureOptions::LINEAR)
}

/// Draws a 5-point star icon (filled when favorited, stroked otherwise).
pub fn draw_star_icon(
    painter: &egui::Painter,
    center: Pos2,
    outer_r: f32,
    filled: bool,
    color: Color32,
) {
    let inner_r = outer_r * 0.44;
    let mut pts = Vec::with_capacity(10);
    for i in 0..10 {
        let angle = -PI / 2.0 + (i as f32) * (PI / 5.0);
        let r = if i % 2 == 0 { outer_r } else { inner_r };
        pts.push(Pos2::new(
            center.x + angle.cos() * r,
            center.y + angle.sin() * r,
        ));
    }

    if filled {
        // Fill star using triangles from center so concave star fills cleanly in egui
        for i in 0..10 {
            let p1 = pts[i];
            let p2 = pts[(i + 1) % 10];
            painter.add(Shape::convex_polygon(
                vec![center, p1, p2],
                color,
                Stroke::NONE,
            ));
        }
    } else {
        painter.add(Shape::closed_line(pts, Stroke::new(1.4, color)));
    }
}

/// Draws a 1.5px-stroke monitor icon.
pub fn draw_monitor_icon(painter: &egui::Painter, rect: Rect, color: Color32, filled: bool) {
    let stroke = Stroke::new(1.5, color);
    let screen = Rect::from_min_max(
        Pos2::new(rect.left() + 1.5, rect.top() + 2.5),
        Pos2::new(rect.right() - 1.5, rect.bottom() - 5.5),
    );
    if filled {
        painter.rect_filled(screen, CornerRadius::same(2), color);
    } else {
        painter.rect_stroke(screen, CornerRadius::same(2), stroke, StrokeKind::Middle);
    }
    let cx = rect.center().x;
    painter.line_segment(
        [
            Pos2::new(cx, screen.bottom()),
            Pos2::new(cx, rect.bottom() - 2.0),
        ],
        stroke,
    );
    painter.line_segment(
        [
            Pos2::new(cx - 4.0, rect.bottom() - 2.0),
            Pos2::new(cx + 4.0, rect.bottom() - 2.0),
        ],
        stroke,
    );
}

/// Draws a 1.5px-stroke plus icon.
pub fn draw_plus_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let stroke = Stroke::new(1.6, color);
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.34;
    painter.line_segment([Pos2::new(c.x - r, c.y), Pos2::new(c.x + r, c.y)], stroke);
    painter.line_segment([Pos2::new(c.x, c.y - r), Pos2::new(c.x, c.y + r)], stroke);
}

/// Draws a 1.5px-stroke settings gear icon.
pub fn draw_gear_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r_inner = rect.width().min(rect.height()) * 0.16;
    let r_outer = rect.width().min(rect.height()) * 0.32;
    let stroke = Stroke::new(1.4, color);
    painter.circle_stroke(c, r_inner, stroke);
    painter.circle_stroke(c, r_outer, stroke);
    for i in 0..8 {
        let a = (i as f32) * (PI / 4.0);
        let p0 = Pos2::new(c.x + a.cos() * r_outer, c.y + a.sin() * r_outer);
        let p1 = Pos2::new(
            c.x + a.cos() * (r_outer + 2.2),
            c.y + a.sin() * (r_outer + 2.2),
        );
        painter.line_segment([p0, p1], stroke);
    }
}

/// Draws a magnifying glass search icon.
pub fn draw_search_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let stroke = Stroke::new(1.4, color);
    let c = Pos2::new(rect.left() + rect.width() * 0.42, rect.top() + rect.height() * 0.42);
    let r = rect.width().min(rect.height()) * 0.28;
    painter.circle_stroke(c, r, stroke);
    painter.line_segment(
        [
            Pos2::new(c.x + r * 0.72, c.y + r * 0.72),
            Pos2::new(rect.right() - 2.0, rect.bottom() - 2.0),
        ],
        stroke,
    );
}

/// Draws a 2x2 grid view icon.
pub fn draw_grid_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let pad = 2.0;
    let gap = 2.5;
    let cell = (rect.width().min(rect.height()) - pad * 2.0 - gap) * 0.5;
    for row in 0..2 {
        for col in 0..2 {
            let x = rect.left() + pad + col as f32 * (cell + gap);
            let y = rect.top() + pad + row as f32 * (cell + gap);
            painter.rect_filled(
                Rect::from_min_size(Pos2::new(x, y), egui::vec2(cell, cell)),
                CornerRadius::same(1),
                color,
            );
        }
    }
}

/// Draws a 3-line list view icon.
pub fn draw_list_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    for i in 0..3 {
        let y = rect.top() + 3.5 + i as f32 * ((rect.height() - 7.0) * 0.5);
        painter.line_segment(
            [Pos2::new(rect.left() + 2.0, y), Pos2::new(rect.right() - 2.0, y)],
            stroke,
        );
    }
}

/// Draws a horizontal `...` ellipsis icon.
pub fn draw_dots_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let cy = rect.center().y;
    let cx = rect.center().x;
    for dx in [-4.5_f32, 0.0, 4.5] {
        painter.circle_filled(Pos2::new(cx + dx, cy), 1.35, color);
    }
}

/// Draws a Windows RDP connection-bar pushpin icon (upright when pinned, tilted 42° when unpinned).
pub fn draw_pin_icon(painter: &egui::Painter, rect: Rect, pinned: bool, color: Color32) {
    let c = rect.center();
    let angle = if pinned { 0.0_f32 } else { 42.0_f32.to_radians() };
    let (sin_a, cos_a) = angle.sin_cos();
    let pt = |dx: f32, dy: f32| -> Pos2 {
        Pos2::new(c.x + dx * cos_a - dy * sin_a, c.y + dx * sin_a + dy * cos_a)
    };

    let stroke = Stroke::new(1.4, color);

    // Pushpin head cap + body + collar
    let body = vec![
        pt(-2.8, -5.2),
        pt(2.8, -5.2),
        pt(2.2, -1.0),
        pt(4.2, 1.0),
        pt(-4.2, 1.0),
        pt(-2.2, -1.0),
    ];

    if pinned {
        painter.add(Shape::convex_polygon(
            vec![pt(-2.8, -5.2), pt(2.8, -5.2), pt(2.2, -1.0), pt(-2.2, -1.0)],
            color,
            Stroke::NONE,
        ));
        painter.add(Shape::convex_polygon(
            vec![pt(-2.2, -1.0), pt(2.2, -1.0), pt(4.2, 1.0), pt(-4.2, 1.0)],
            color,
            Stroke::NONE,
        ));
    } else {
        painter.add(Shape::closed_line(body, stroke));
    }

    // Needle stem
    painter.line_segment([pt(0.0, 1.0), pt(0.0, 5.6)], Stroke::new(1.5, color));
}

/// Draws the classic 4-bar ascending RDP connection-quality signal indicator.
pub fn draw_signal_bars_icon(
    painter: &egui::Painter,
    rect: Rect,
    active_bars: u8,
    active_color: Color32,
    muted_color: Color32,
) {
    let bar_w = 2.2_f32;
    let gap = 1.6_f32;
    let total_w = bar_w * 4.0 + gap * 3.0;
    let start_x = rect.center().x - total_w * 0.5;
    let baseline_y = rect.center().y + 5.5;
    let heights = [3.5_f32, 6.0, 8.5, 11.0];

    for (i, &h) in heights.iter().enumerate() {
        let x = start_x + i as f32 * (bar_w + gap);
        let r = Rect::from_min_max(
            Pos2::new(x, baseline_y - h),
            Pos2::new(x + bar_w, baseline_y),
        );
        let col = if (i as u8) < active_bars {
            active_color
        } else {
            muted_color
        };
        painter.rect_filled(r, CornerRadius::same(1), col);
    }
}

/// Draws a crisp Windows 11 minimize horizontal bar glyph.
pub fn draw_minimize_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let y = c.y + 0.5;
    painter.line_segment(
        [Pos2::new(c.x - 4.5, y), Pos2::new(c.x + 4.5, y)],
        Stroke::new(1.4, color),
    );
}

/// Draws a crisp Windows 11 overlapping twin-window restore-down glyph.
pub fn draw_restore_window_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.3, color);

    // Front window square
    let front = Rect::from_min_max(
        Pos2::new(c.x - 4.5, c.y - 2.3),
        Pos2::new(c.x + 2.3, c.y + 4.5),
    );
    painter.rect_stroke(front, CornerRadius::same(1), stroke, StrokeKind::Middle);

    // Back top-right window L-frame
    let back_top_left = Pos2::new(c.x - 2.3, c.y - 4.5);
    let back_top_right = Pos2::new(c.x + 4.5, c.y - 4.5);
    let back_bot_right = Pos2::new(c.x + 4.5, c.y + 2.3);
    painter.line_segment([Pos2::new(back_top_left.x, c.y - 2.3), back_top_left], stroke);
    painter.line_segment([back_top_left, back_top_right], stroke);
    painter.line_segment([back_top_right, back_bot_right], stroke);
    painter.line_segment([back_bot_right, Pos2::new(c.x + 2.3, back_bot_right.y)], stroke);
}

/// Draws a crisp four-corner fullscreen expand glyph.
pub fn draw_fullscreen_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = 4.6_f32;
    let leg = 3.0_f32;
    let stroke = Stroke::new(1.4, color);

    // Top-left
    painter.line_segment([Pos2::new(c.x - r, c.y - r + leg), Pos2::new(c.x - r, c.y - r)], stroke);
    painter.line_segment([Pos2::new(c.x - r, c.y - r), Pos2::new(c.x - r + leg, c.y - r)], stroke);
    // Top-right
    painter.line_segment([Pos2::new(c.x + r - leg, c.y - r), Pos2::new(c.x + r, c.y - r)], stroke);
    painter.line_segment([Pos2::new(c.x + r, c.y - r), Pos2::new(c.x + r, c.y - r + leg)], stroke);
    // Bottom-left
    painter.line_segment([Pos2::new(c.x - r, c.y + r - leg), Pos2::new(c.x - r, c.y + r)], stroke);
    painter.line_segment([Pos2::new(c.x - r, c.y + r), Pos2::new(c.x - r + leg, c.y + r)], stroke);
    // Bottom-right
    painter.line_segment([Pos2::new(c.x + r - leg, c.y + r), Pos2::new(c.x + r, c.y + r)], stroke);
    painter.line_segment([Pos2::new(c.x + r, c.y + r), Pos2::new(c.x + r, c.y + r - leg)], stroke);
}

/// Draws a crisp Windows 11 close (`X`) glyph.
pub fn draw_close_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = 4.2_f32;
    let stroke = Stroke::new(1.4, color);
    painter.line_segment([Pos2::new(c.x - r, c.y - r), Pos2::new(c.x + r, c.y + r)], stroke);
    painter.line_segment([Pos2::new(c.x + r, c.y - r), Pos2::new(c.x - r, c.y + r)], stroke);
}

/// Draws a crisp viewport-scaling glyph (fit-to-window frame vs geometric 1:1 native pixel indicator).
pub fn draw_scale_mode_icon(painter: &egui::Painter, rect: Rect, one_to_one: bool, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.35, color);
    if one_to_one {
        // Left "1"
        painter.line_segment([Pos2::new(c.x - 3.6, c.y - 3.6), Pos2::new(c.x - 3.6, c.y + 3.6)], stroke);
        painter.line_segment([Pos2::new(c.x - 5.0, c.y - 2.2), Pos2::new(c.x - 3.6, c.y - 3.6)], stroke);
        // Colon ":"
        painter.circle_filled(Pos2::new(c.x, c.y - 1.8), 1.0, color);
        painter.circle_filled(Pos2::new(c.x, c.y + 1.8), 1.0, color);
        // Right "1"
        painter.line_segment([Pos2::new(c.x + 3.6, c.y - 3.6), Pos2::new(c.x + 3.6, c.y + 3.6)], stroke);
        painter.line_segment([Pos2::new(c.x + 2.2, c.y - 2.2), Pos2::new(c.x + 3.6, c.y - 3.6)], stroke);
    } else {
        // Outer viewport frame + inner fitted screen box
        let outer = Rect::from_center_size(c, egui::vec2(11.0, 9.0));
        let inner = Rect::from_center_size(c, egui::vec2(5.2, 4.0));
        painter.rect_stroke(outer, CornerRadius::same(1), stroke, StrokeKind::Middle);
        painter.rect_filled(inner, CornerRadius::same(1), color);
    }
}

/// Draws a crisp 1.5px vector key icon for the Password Store navigation rail item.
pub fn draw_key_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.5, color);
    // Key bow (ring) on left
    painter.circle_stroke(Pos2::new(c.x - 3.6, c.y), 3.4, stroke);
    // Key blade extending right + teeth
    painter.line_segment([Pos2::new(c.x - 0.2, c.y), Pos2::new(c.x + 7.0, c.y)], stroke);
    painter.line_segment([Pos2::new(c.x + 4.2, c.y), Pos2::new(c.x + 4.2, c.y + 3.0)], stroke);
    painter.line_segment([Pos2::new(c.x + 6.6, c.y), Pos2::new(c.x + 6.6, c.y + 2.4)], stroke);
}
