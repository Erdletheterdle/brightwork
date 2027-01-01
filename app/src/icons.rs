//! Icons drawn with vector shapes, so they're sharp at any size (touch mode makes them bigger).

use crate::tools::Tool;
use eframe::egui::{self, pos2, vec2, Color32, Painter, Pos2, Rect, Shape, Stroke};

/// The window icon: a warm-to-cool gradient tile with a bright spot.
pub fn app_icon() -> egui::IconData {
    let n = 64u32;
    let mut rgba = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = (x as f32 / n as f32, y as f32 / n as f32);
            // rounded corners
            let r = 12.0;
            let cx = (x as f32).clamp(r, n as f32 - r);
            let cy = (y as f32).clamp(r, n as f32 - r);
            let inside = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt() <= r;
            let d = ((fx - 0.62).powi(2) + (fy - 0.38).powi(2)).sqrt();
            let glow = (1.0 - d * 3.2).clamp(0.0, 1.0);
            let base = [40.0 + 200.0 * fx, 90.0 + 60.0 * (1.0 - fy), 200.0 - 120.0 * fx];
            let px = |c: f32| (c + (255.0 - c) * glow).clamp(0.0, 255.0) as u8;
            rgba.extend_from_slice(&[px(base[0]), px(base[1]), px(base[2]), if inside { 255 } else { 0 }]);
        }
    }
    egui::IconData { rgba, width: n, height: n }
}

fn p(r: Rect, x: f32, y: f32) -> Pos2 {
    pos2(r.left() + r.width() * x, r.top() + r.height() * y)
}

pub fn paint_tool(painter: &Painter, rect: Rect, tool: Tool, color: Color32) {
    let r = rect.shrink(rect.width() * 0.18);
    let w = (rect.width() / 18.0).max(1.5);
    let s = Stroke::new(w, color);
    let dashed = |a: Pos2, b: Pos2| painter.extend(Shape::dashed_line(&[a, b], Stroke::new(w * 0.8, color), w * 2.0, w * 1.5));
    match tool {
        Tool::Hand => {
            // open hand: palm and four fingers
            painter.rect_stroke(Rect::from_min_max(p(r, 0.2, 0.45), p(r, 0.8, 0.95)), w * 2.0, s, egui::StrokeKind::Middle);
            for (i, top) in [0.12, 0.02, 0.05, 0.15].iter().enumerate() {
                let x = 0.27 + i as f32 * 0.15;
                painter.line_segment([p(r, x, 0.5), p(r, x, *top)], s);
            }
            painter.line_segment([p(r, 0.2, 0.65), p(r, 0.02, 0.45)], s);
        }
        Tool::Move => {
            let c = p(r, 0.5, 0.5);
            for (dx, dy) in [(0.0, -0.48), (0.0, 0.48), (-0.48, 0.0), (0.48, 0.0)] {
                let tip = c + vec2(dx, dy) * r.width();
                painter.line_segment([c, tip], s);
                let back = vec2(-dx, -dy).normalized() * r.width() * 0.16;
                let side = vec2(back.y, -back.x);
                painter.line_segment([tip, tip + back + side], s);
                painter.line_segment([tip, tip + back - side], s);
            }
        }
        Tool::RectSelect => {
            let (a, b, c, d) = (p(r, 0.05, 0.15), p(r, 0.95, 0.15), p(r, 0.95, 0.85), p(r, 0.05, 0.85));
            dashed(a, b);
            dashed(b, c);
            dashed(c, d);
            dashed(d, a);
        }
        Tool::EllipseSelect => {
            let pts: Vec<Pos2> = (0..=32).map(|i| {
                let t = i as f32 / 32.0 * std::f32::consts::TAU;
                p(r, 0.5 + 0.47 * t.cos(), 0.5 + 0.36 * t.sin())
            }).collect();
            painter.extend(Shape::dashed_line(&pts, Stroke::new(w * 0.8, color), w * 2.0, w * 1.5));
        }
        Tool::Lasso => {
            let pts: Vec<Pos2> = (0..=28).map(|i| {
                let t = i as f32 / 28.0 * std::f32::consts::TAU;
                let wob = 1.0 + 0.12 * (t * 3.0).sin();
                p(r, 0.52 + 0.42 * wob * t.cos(), 0.42 + 0.3 * wob * t.sin())
            }).collect();
            painter.extend(Shape::dashed_line(&pts, Stroke::new(w * 0.8, color), w * 2.0, w * 1.5));
            painter.line_segment([p(r, 0.3, 0.68), p(r, 0.2, 0.98)], s);
        }
        Tool::MagicWand => {
            painter.line_segment([p(r, 0.05, 0.95), p(r, 0.62, 0.38)], Stroke::new(w * 1.6, color));
            for (dx, dy) in [(0.0, -1.0), (1.0, 0.0), (0.7, -0.7), (-0.7, -0.7), (0.7, 0.7)] {
                let c = p(r, 0.75, 0.25);
                painter.line_segment([c + vec2(dx, dy) * r.width() * 0.08, c + vec2(dx, dy) * r.width() * 0.22], s);
            }
        }
        Tool::Crop => {
            painter.line_segment([p(r, 0.25, 0.0), p(r, 0.25, 0.75)], s);
            painter.line_segment([p(r, 0.25, 0.75), p(r, 1.0, 0.75)], s);
            painter.line_segment([p(r, 0.0, 0.25), p(r, 0.75, 0.25)], s);
            painter.line_segment([p(r, 0.75, 0.25), p(r, 0.75, 1.0)], s);
        }
        Tool::Brush => {
            painter.line_segment([p(r, 0.95, 0.05), p(r, 0.42, 0.58)], Stroke::new(w * 1.4, color));
            painter.circle_filled(p(r, 0.3, 0.7), r.width() * 0.16, color);
            painter.line_segment([p(r, 0.2, 0.8), p(r, 0.02, 0.98)], Stroke::new(w * 1.6, color));
        }
        Tool::Eraser => {
            let pts = vec![p(r, 0.55, 0.05), p(r, 0.98, 0.45), p(r, 0.48, 0.95), p(r, 0.05, 0.55)];
            painter.add(Shape::closed_line(pts, s));
            painter.line_segment([p(r, 0.3, 0.3), p(r, 0.72, 0.72)], s);
            painter.line_segment([p(r, 0.45, 0.98), p(r, 1.0, 0.98)], s);
        }
        Tool::Clone => {
            painter.rect_stroke(Rect::from_min_max(p(r, 0.15, 0.62), p(r, 0.85, 0.82)), w, s, egui::StrokeKind::Middle);
            painter.line_segment([p(r, 0.5, 0.62), p(r, 0.5, 0.3)], Stroke::new(w * 1.6, color));
            painter.circle_stroke(p(r, 0.5, 0.18), r.width() * 0.14, s);
            painter.line_segment([p(r, 0.05, 0.95), p(r, 0.95, 0.95)], s);
        }
        Tool::Fill => {
            let pts = vec![p(r, 0.15, 0.4), p(r, 0.5, 0.05), p(r, 0.85, 0.4), p(r, 0.5, 0.78)];
            painter.add(Shape::closed_line(pts, s));
            painter.circle_filled(p(r, 0.9, 0.78), r.width() * 0.1, color);
            painter.line_segment([p(r, 0.85, 0.4), p(r, 0.9, 0.66)], s);
        }
        Tool::Gradient => {
            let full = Rect::from_min_max(p(r, 0.0, 0.15), p(r, 1.0, 0.85));
            painter.rect_stroke(full, w, s, egui::StrokeKind::Middle);
            for i in 0..5 {
                let x = 0.1 + i as f32 * 0.2;
                let a = (40 + i * 50) as u8;
                painter.rect_filled(Rect::from_min_max(p(r, x - 0.1, 0.2), p(r, x + 0.1, 0.8)), 0.0, Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), a));
            }
        }
        Tool::Shape => {
            // a square overlapped by a circle
            painter.rect_stroke(Rect::from_min_max(p(r, 0.05, 0.3), p(r, 0.6, 0.95)), 1.0, s, egui::StrokeKind::Middle);
            painter.circle_stroke(p(r, 0.62, 0.38), r.width() * 0.32, s);
        }
        Tool::Pen => {
            // a curve with two square points and a handle
            let a = p(r, 0.08, 0.85);
            let b = p(r, 0.92, 0.3);
            let c1 = p(r, 0.2, 0.15);
            let c2 = p(r, 0.55, 0.95);
            painter.add(egui::epaint::CubicBezierShape::from_points_stroke([a, c1, c2, b], false, Color32::TRANSPARENT, s));
            let sq = r.width() * 0.14;
            painter.rect_filled(Rect::from_center_size(a, vec2(sq, sq)), 0.0, color);
            painter.rect_filled(Rect::from_center_size(b, vec2(sq, sq)), 0.0, color);
            painter.line_segment([a, c1], Stroke::new(w * 0.6, color));
            painter.circle_filled(c1, sq * 0.45, color);
        }
        Tool::Heal => {
            // a plaster: rounded bar at 45° with a pad and dots
            let c = r.center();
            let d = vec2(r.width() * 0.36, -r.height() * 0.36);
            let n = vec2(r.width() * 0.16, r.height() * 0.16);
            let pts = vec![c - d - n, c + d - n, c + d + n, c - d + n];
            painter.add(Shape::closed_line(pts, s));
            painter.add(Shape::closed_line(vec![c - d * 0.3 - n, c + d * 0.3 - n, c + d * 0.3 + n, c - d * 0.3 + n], s));
            painter.circle_filled(c, w * 0.6, color);
        }
        Tool::Retouch => {
            // a pointing finger smudging a short wave (dodge, burn, sponge, smudge, blur and sharpen live here)
            painter.circle_stroke(p(r, 0.35, 0.35), r.width() * 0.22, s);
            painter.line_segment([p(r, 0.5, 0.5), p(r, 0.9, 0.9)], Stroke::new(w * 1.6, color));
            painter.add(Shape::line(vec![p(r, 0.05, 0.9), p(r, 0.2, 0.8), p(r, 0.35, 0.9), p(r, 0.5, 0.8)], s));
        }
        Tool::Eyedropper => {
            painter.line_segment([p(r, 0.05, 0.95), p(r, 0.6, 0.4)], Stroke::new(w * 1.3, color));
            painter.circle_filled(p(r, 0.75, 0.25), r.width() * 0.18, color);
            painter.line_segment([p(r, 0.5, 0.3), p(r, 0.7, 0.5)], Stroke::new(w * 1.6, color));
        }
        Tool::Text => {
            painter.line_segment([p(r, 0.1, 0.1), p(r, 0.9, 0.1)], Stroke::new(w * 1.5, color));
            painter.line_segment([p(r, 0.5, 0.1), p(r, 0.5, 0.92)], Stroke::new(w * 1.5, color));
            painter.line_segment([p(r, 0.32, 0.92), p(r, 0.68, 0.92)], s);
        }
    }
}

/// Small action icons for the top bar.
#[derive(Clone, Copy)]
pub enum Action {
    Undo,
    Redo,
    ZoomIn,
    ZoomOut,
    Fit,
    Open,
    Save,
}

pub fn paint_action(painter: &Painter, rect: Rect, a: Action, color: Color32) {
    let r = rect.shrink(rect.width() * 0.22);
    let w = (rect.width() / 16.0).max(1.5);
    let s = Stroke::new(w, color);
    let arc = |flip: bool| {
        let pts: Vec<Pos2> = (0..=16).map(|i| {
            let t = std::f32::consts::PI * (0.15 + 0.85 * i as f32 / 16.0);
            let x = 0.5 + 0.42 * t.cos() * if flip { -1.0 } else { 1.0 };
            p(r, x, 0.62 - 0.42 * t.sin())
        }).collect();
        let end = *pts.last().unwrap();
        painter.add(Shape::line(pts, s));
        let d = if flip { 1.0 } else { -1.0 };
        painter.line_segment([end, end + vec2(d * r.width() * 0.05, -r.height() * 0.25)], s);
        painter.line_segment([end, end + vec2(d * -r.width() * 0.22, -r.height() * 0.05)], s);
    };
    match a {
        Action::Undo => arc(false),
        Action::Redo => arc(true),
        Action::ZoomIn | Action::ZoomOut => {
            painter.circle_stroke(p(r, 0.42, 0.42), r.width() * 0.36, s);
            painter.line_segment([p(r, 0.68, 0.68), p(r, 1.0, 1.0)], Stroke::new(w * 1.5, color));
            painter.line_segment([p(r, 0.26, 0.42), p(r, 0.58, 0.42)], s);
            if matches!(a, Action::ZoomIn) {
                painter.line_segment([p(r, 0.42, 0.26), p(r, 0.42, 0.58)], s);
            }
        }
        Action::Fit => {
            for (x, y, dx, dy) in [(0.0, 0.0, 1.0, 1.0), (1.0, 0.0, -1.0, 1.0), (0.0, 1.0, 1.0, -1.0), (1.0, 1.0, -1.0, -1.0)] {
                let c = p(r, x, y);
                painter.line_segment([c, c + vec2(dx * r.width() * 0.3, 0.0)], s);
                painter.line_segment([c, c + vec2(0.0, dy * r.height() * 0.3)], s);
            }
        }
        Action::Open => {
            let pts = vec![p(r, 0.0, 0.2), p(r, 0.35, 0.2), p(r, 0.45, 0.32), p(r, 1.0, 0.32), p(r, 1.0, 0.9), p(r, 0.0, 0.9)];
            painter.add(Shape::closed_line(pts, s));
        }
        Action::Save => {
            painter.rect_stroke(Rect::from_min_max(p(r, 0.05, 0.05), p(r, 0.95, 0.95)), w, s, egui::StrokeKind::Middle);
            painter.rect_stroke(Rect::from_min_max(p(r, 0.25, 0.05), p(r, 0.75, 0.35)), 0.0, s, egui::StrokeKind::Middle);
            painter.rect_stroke(Rect::from_min_max(p(r, 0.2, 0.55), p(r, 0.8, 0.95)), 0.0, s, egui::StrokeKind::Middle);
        }
    }
}
