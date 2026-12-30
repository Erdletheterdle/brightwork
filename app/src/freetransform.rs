//! Free transform: move, scale (from corners and edges) and rotate the active layer, or what's
//! selected on it. While it's open the content is shown as a GPU-drawn preview; Apply renders it
//! at full quality as one undo step.

use crate::app::{App, Tab};
use crate::canvas::Interaction;
use brightwork_core::transform::{self, Placement};
use brightwork_core::{Document, Rect};
use eframe::egui::{self, pos2, vec2, Color32, Pos2, Stroke as Line, Vec2};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Grab {
    Move,
    Rotate,
    /// Corner or edge, as signs: (-1,-1) top-left … (1,0) right edge.
    Scale(i8, i8),
}

pub struct FreeTransform {
    pub from: Rect,
    pub place: Placement,
    pub before: Document,
    tex: egui::TextureHandle,
    drag: Option<(Grab, Vec2, Placement)>,
}

/// Longest side of the on-screen preview texture.
const PREVIEW_MAX: u32 = 2048;

impl App {
    pub fn start_free_transform(&mut self, ctx: &egui::Context) {
        if self.layer_locked() {
            return;
        }
        let Some(tab) = self.tab_mut() else { return };
        crate::canvas::cancel_interaction(tab);
        let before = tab.doc.clone();
        let (moving, rest) = transform::lift(&tab.doc.active_layer().pixels, tab.doc.selection.as_deref());
        let Some(from) = transform::content_bounds(&moving, None) else {
            self.error("There's nothing to transform here: the layer (or the selected part of it) is empty.");
            return;
        };
        let piece = image::imageops::crop_imm(&moving, from.x, from.y, from.w, from.h).to_image();
        let scale = (PREVIEW_MAX as f32 / from.w.max(from.h) as f32).min(1.0);
        let piece = if scale < 1.0 {
            transform::resize_rgba(&piece, ((from.w as f32 * scale) as u32).max(1), ((from.h as f32 * scale) as u32).max(1), transform::Resample::Bilinear)
        } else {
            piece
        };
        let img = egui::ColorImage::from_rgba_unmultiplied([piece.width() as usize, piece.height() as usize], piece.as_raw());
        let tex = ctx.load_texture("free-transform", img, egui::TextureOptions::LINEAR);
        tab.doc.active_layer_mut().pixels = Arc::new(rest);
        tab.doc.selection = None;
        tab.refresh();
        tab.interaction = Interaction::Transform(Box::new(FreeTransform { from, place: Placement::identity(from), before, tex, drag: None }));
    }

    pub fn transforming(&self) -> bool {
        self.tab().is_some_and(|t| matches!(t.interaction, Interaction::Transform(_)))
    }

    pub fn apply_free_transform(&mut self) {
        let Some(tab) = self.tab_mut() else { return };
        if let Interaction::Transform(ft) = std::mem::replace(&mut tab.interaction, Interaction::None) {
            let mut doc = ft.before.clone();
            if ft.place.is_identity(ft.from) {
                tab.doc = doc;
                tab.refresh();
                return;
            }
            transform::free_transform(&mut doc, ft.from, &ft.place);
            tab.doc = doc;
            tab.commit("Free transform", ft.before);
        }
    }

    pub fn cancel_free_transform(&mut self) {
        if let Some(tab) = self.tab_mut() {
            cancel(tab);
        }
    }
}

pub fn cancel(tab: &mut Tab) {
    if let Interaction::Transform(ft) = std::mem::replace(&mut tab.interaction, Interaction::None) {
        tab.doc = ft.before;
        tab.refresh();
    }
}

fn rot(v: Vec2, deg: f32) -> Vec2 {
    let (s, c) = deg.to_radians().sin_cos();
    vec2(v.x * c - v.y * s, v.x * s + v.y * c)
}

impl FreeTransform {
    fn corners_screen(&self, view: &crate::canvas::View) -> [Pos2; 4] {
        self.place.corners(self.from).map(|(x, y)| view.to_screen(vec2(x, y)))
    }

    fn handles(&self, view: &crate::canvas::View) -> Vec<(Grab, Pos2)> {
        let c = self.corners_screen(view);
        let mid = |a: Pos2, b: Pos2| pos2((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
        let top = mid(c[0], c[1]);
        let centre = mid(c[0], c[2]);
        let up = (top - centre).normalized();
        let up = if up.is_finite() { up } else { vec2(0.0, -1.0) };
        vec![
            (Grab::Scale(-1, -1), c[0]),
            (Grab::Scale(1, -1), c[1]),
            (Grab::Scale(1, 1), c[2]),
            (Grab::Scale(-1, 1), c[3]),
            (Grab::Scale(0, -1), top),
            (Grab::Scale(1, 0), mid(c[1], c[2])),
            (Grab::Scale(0, 1), mid(c[2], c[3])),
            (Grab::Scale(-1, 0), mid(c[3], c[0])),
            (Grab::Rotate, top + up * 36.0),
        ]
    }

    fn inside(&self, p: Vec2) -> bool {
        let local = rot(p - vec2(self.place.cx, self.place.cy), -self.place.angle_deg);
        local.x.abs() <= self.from.w as f32 * self.place.sx.abs() / 2.0 && local.y.abs() <= self.from.h as f32 * self.place.sy.abs() / 2.0
    }

    /// What a press at `screen` grabs: a handle, the inside (move), or outside the box (rotate).
    fn hit(&self, view: &crate::canvas::View, screen: Pos2, reach: f32) -> Grab {
        if let Some((g, _)) = self.handles(view).into_iter().filter(|(_, p)| p.distance(screen) <= reach).min_by(|a, b| a.1.distance(screen).total_cmp(&b.1.distance(screen))) {
            return g;
        }
        if self.inside(view.to_canvas(screen)) { Grab::Move } else { Grab::Rotate }
    }

    fn drag_to(&mut self, g: Grab, start: Vec2, now: Vec2, at_start: Placement, free_aspect: bool, snap: bool) {
        let c0 = vec2(at_start.cx, at_start.cy);
        match g {
            Grab::Move => {
                let d = now - start;
                self.place.cx = at_start.cx + d.x;
                self.place.cy = at_start.cy + d.y;
            }
            Grab::Rotate => {
                let a0 = (start - c0).angle();
                let a1 = (now - c0).angle();
                let mut a = at_start.angle_deg + (a1 - a0).to_degrees();
                if snap {
                    a = (a / 15.0).round() * 15.0;
                }
                self.place.angle_deg = ((a + 180.0).rem_euclid(360.0)) - 180.0;
            }
            Grab::Scale(hx, hy) => {
                let (fw, fh) = (self.from.w as f32, self.from.h as f32);
                let (hw, hh) = (fw * at_start.sx / 2.0, fh * at_start.sy / 2.0);
                // work in the box's own (unrotated) frame, anchored at the opposite handle
                let p = rot(now - c0, -at_start.angle_deg);
                let opp = vec2(-hx as f32 * hw, -hy as f32 * hh);
                let mut sx = at_start.sx;
                let mut sy = at_start.sy;
                if hx != 0 {
                    sx = (p.x - opp.x) * hx as f32 / fw;
                }
                if hy != 0 {
                    sy = (p.y - opp.y) * hy as f32 / fh;
                }
                if hx != 0 && hy != 0 && !free_aspect {
                    // corners keep the proportions: follow the drag along the diagonal
                    let k = ((sx / at_start.sx) + (sy / at_start.sy)) / 2.0;
                    sx = at_start.sx * k;
                    sy = at_start.sy * k;
                }
                let min = 1.0 / fw.max(fh);
                let fix = |s: f32| if s.abs() < min { min.copysign(if s == 0.0 { 1.0 } else { s }) } else { s };
                sx = fix(sx);
                sy = fix(sy);
                // keep the opposite handle where it was
                let new_centre_local = vec2(opp.x + hx as f32 * fw * sx / 2.0, opp.y + hy as f32 * fh * sy / 2.0);
                let nc = if hx == 0 { vec2(0.0, new_centre_local.y) } else if hy == 0 { vec2(new_centre_local.x, 0.0) } else { new_centre_local };
                let c = c0 + rot(nc, at_start.angle_deg);
                self.place = Placement { cx: c.x, cy: c.y, sx, sy, angle_deg: at_start.angle_deg };
            }
        }
    }
}

/// Pointer and touch input while transforming. Returns true when it used the input.
pub fn input(tab: &mut Tab, ctx: &egui::Context, response: &egui::Response, touch_mode: bool) -> bool {
    let view = tab.view.clone();
    let Interaction::Transform(ft) = &mut tab.interaction else { return false };
    // two fingers: pinch scales, twist rotates, drag moves (the content, not the view)
    if let Some(mt) = ctx.multi_touch().filter(|m| m.num_touches >= 2) {
        ft.drag = None;
        ft.place.sx *= mt.zoom_delta;
        ft.place.sy *= mt.zoom_delta;
        ft.place.angle_deg += mt.rotation_delta.to_degrees();
        ft.place.cx += mt.translation_delta.x / view.zoom;
        ft.place.cy += mt.translation_delta.y / view.zoom;
        return true;
    }
    let reach = if touch_mode { 26.0 } else { 10.0 };
    if response.drag_started() {
        if let Some(press) = ctx.input(|i| i.pointer.press_origin()) {
            let g = ft.hit(&view, press, reach);
            ft.drag = Some((g, view.to_canvas(press), ft.place));
        }
    }
    if let (Some((g, start, at)), Some(now)) = (ft.drag, response.interact_pointer_pos()) {
        let (shift, _) = ctx.input(|i| (i.modifiers.shift, i.modifiers.alt));
        ft.drag_to(g, start, view.to_canvas(now), at, shift, shift);
    }
    if !response.dragged() {
        ft.drag = None;
    }
    if let Some(h) = response.hover_pos() {
        let icon = match ft.hit(&view, h, reach) {
            Grab::Move => egui::CursorIcon::Move,
            Grab::Rotate => egui::CursorIcon::Alias,
            Grab::Scale(x, y) if x != 0 && y != 0 => {
                if (x * y > 0) == (ft.place.angle_deg.abs() < 45.0 || ft.place.angle_deg.abs() > 135.0) { egui::CursorIcon::ResizeNwSe } else { egui::CursorIcon::ResizeNeSw }
            }
            Grab::Scale(0, _) => egui::CursorIcon::ResizeVertical,
            Grab::Scale(_, _) => egui::CursorIcon::ResizeHorizontal,
        };
        ctx.set_cursor_icon(icon);
    }
    true
}

pub fn draw(tab: &Tab, painter: &egui::Painter, touch_mode: bool) {
    let Interaction::Transform(ft) = &tab.interaction else { return };
    let c = ft.corners_screen(&tab.view);
    let mut mesh = egui::Mesh::with_texture(ft.tex.id());
    for (p, uv) in c.iter().zip([pos2(0.0, 0.0), pos2(1.0, 0.0), pos2(1.0, 1.0), pos2(0.0, 1.0)]) {
        mesh.vertices.push(egui::epaint::Vertex { pos: *p, uv, color: Color32::WHITE });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
    let dark = Line::new(3.0, Color32::from_black_alpha(160));
    let white = Line::new(1.5, Color32::WHITE);
    for i in 0..4 {
        painter.line_segment([c[i], c[(i + 1) % 4]], dark);
        painter.line_segment([c[i], c[(i + 1) % 4]], white);
    }
    let r = if touch_mode { 11.0 } else { 5.0 };
    for (g, p) in ft.handles(&tab.view) {
        if g == Grab::Rotate {
            let top = pos2((c[0].x + c[1].x) / 2.0, (c[0].y + c[1].y) / 2.0);
            painter.line_segment([top, p], white);
            painter.circle(p, r, Color32::WHITE, Line::new(1.0, Color32::BLACK));
        } else {
            painter.rect(egui::Rect::from_center_size(p, vec2(r * 2.0, r * 2.0)), 1.0, Color32::WHITE, Line::new(1.0, Color32::BLACK), egui::StrokeKind::Middle);
        }
    }
}

/// Top bar while transforming: exact numbers and Apply / Cancel.
pub fn options(app: &mut App, ui: &mut egui::Ui) {
    let touch = app.touch_mode;
    let mut apply = false;
    let mut cancel = false;
    if let Some(tab) = app.tab_mut() {
        if let Interaction::Transform(ft) = &mut tab.interaction {
            ui.label(egui::RichText::new("Free transform").strong());
            let mut w = ft.place.sx * 100.0;
            let mut h = ft.place.sy * 100.0;
            ui.label("W");
            if ui.add(egui::DragValue::new(&mut w).suffix("%").speed(0.5).range(-1000.0..=1000.0)).changed() {
                ft.place.sx = if w.abs() < 0.1 { 0.001 } else { w / 100.0 };
            }
            ui.label("H");
            if ui.add(egui::DragValue::new(&mut h).suffix("%").speed(0.5).range(-1000.0..=1000.0)).changed() {
                ft.place.sy = if h.abs() < 0.1 { 0.001 } else { h / 100.0 };
            }
            ui.label("Angle");
            ui.add(egui::DragValue::new(&mut ft.place.angle_deg).suffix("°").speed(0.5).range(-180.0..=180.0));
            if ui.button("Flip ↔").clicked() {
                ft.place.sx = -ft.place.sx;
            }
            if ui.button("Flip ↕").clicked() {
                ft.place.sy = -ft.place.sy;
            }
            let size = vec2(90.0, if touch { 40.0 } else { 0.0 });
            apply = ui.add(egui::Button::new(egui::RichText::new("✔ Apply").strong()).min_size(size)).clicked();
            cancel = ui.add(egui::Button::new("Cancel").min_size(size)).clicked();
            ui.label(egui::RichText::new("Shift: free proportions / 15° steps").weak());
        }
    }
    let (enter, esc) = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
    if apply || (enter && !ui.ctx().egui_wants_keyboard_input()) {
        app.apply_free_transform();
    } else if cancel || esc {
        app.cancel_free_transform();
    }
}
