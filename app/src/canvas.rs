//! The canvas: zoom and pan, mouse/pen/touch input, the tools, and on-canvas overlays.
//!
//! Touch: one finger uses the current tool (or pans, when "fingers pan" is on because a pen is in use);
//! two fingers pinch-zoom and pan; a quick two-finger tap undoes and a three-finger tap redoes.

use crate::app::{App, Tab};
use crate::tools::{RetouchMode, Tool};
use brightwork_core::retouch::{RetouchKind, RetouchStroke};
use brightwork_core::shapes::{self, ShapeKind, ShapeStyle};
use brightwork_core::document::crop_image;
use crate::strokes::{ActiveStroke, Painter};
use brightwork_core::paint::{self, Brush, BrushMode, Stroke};
use brightwork_core::{selection, transform, Rect};
use eframe::egui::{self, pos2, vec2, Color32, Pos2, Sense, Stroke as Line, Vec2};
use image::RgbaImage;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct View {
    /// Screen points per canvas pixel.
    pub zoom: f32,
    /// Canvas pixel shown at the centre of the view.
    pub center: Vec2,
    pub fit_pending: bool,
    /// Where the canvas was drawn last frame.
    pub viewport: egui::Rect,
}

impl Default for View {
    fn default() -> Self {
        View { zoom: 1.0, center: Vec2::ZERO, fit_pending: true, viewport: egui::Rect::NOTHING }
    }
}

pub const ZOOM_MIN: f32 = 0.01;
pub const ZOOM_MAX: f32 = 64.0;

impl View {
    pub fn to_screen(&self, p: Vec2) -> Pos2 {
        self.viewport.center() + (p - self.center) * self.zoom
    }
    pub fn to_canvas(&self, p: Pos2) -> Vec2 {
        (p - self.viewport.center()) / self.zoom + self.center
    }
    pub fn set_zoom(&mut self, z: f32, anchor: Option<Pos2>) {
        let anchor = anchor.unwrap_or(self.viewport.center());
        let before = self.to_canvas(anchor);
        self.zoom = z.clamp(ZOOM_MIN, ZOOM_MAX);
        let after = self.to_canvas(anchor);
        self.center += before - after;
    }
    pub fn step_zoom(&mut self, zoom_in: bool, anchor: Option<Pos2>) {
        const STEPS: [f32; 20] = [0.01, 0.02, 0.05, 0.0833, 0.125, 0.1667, 0.25, 0.333, 0.5, 0.667, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0, 12.0, 16.0, 32.0];
        let z = if zoom_in {
            STEPS.iter().copied().find(|s| *s > self.zoom * 1.01).unwrap_or(ZOOM_MAX)
        } else {
            STEPS.iter().rev().copied().find(|s| *s < self.zoom / 1.01).unwrap_or(ZOOM_MIN)
        };
        self.set_zoom(z, anchor);
    }
    pub fn fit(&mut self, w: u32, h: u32) {
        let avail = self.viewport.shrink(16.0).size();
        let z = (avail.x / w as f32).min(avail.y / h as f32).min(1.0);
        self.zoom = z.clamp(ZOOM_MIN, ZOOM_MAX);
        self.center = vec2(w as f32, h as f32) / 2.0;
        self.fit_pending = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CropHandle {
    Move,
    /// (horizontal edge, vertical edge): -1 left/top, 0 none, 1 right/bottom
    Edge(i8, i8),
}

pub enum Interaction {
    None,
    Pan,
    /// Fingers on the screen in a multi-touch gesture; tool input is ignored until they all lift.
    Gesture { started: f64, max_touches: usize, moved: f32 },
    Stroke(Box<crate::strokes::ActiveStroke>),
    Selecting { start: Vec2, now: Vec2, points: Vec<(f32, f32)> },
    Crop { rect: [f32; 4], drag: Option<(CropHandle, Vec2, [f32; 4])> },
    Moving { start: Vec2, original: Arc<RgbaImage>, offset: (i64, i64), shown: (i64, i64) },
    Gradient { from: Vec2, to: Vec2 },
    Transform(Box<crate::freetransform::FreeTransform>),
    Shape { from: Vec2, to: Vec2 },
    /// Pen tool: a vector path being drawn or edited.
    Pen(Box<crate::pen::PenWork>),
}

fn checker(ctx: &egui::Context) -> egui::TextureId {
    let id = egui::Id::unique("brightwork-checker");
    if let Some(t) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return t.id();
    }
    let img = egui::ColorImage::new([2, 2], vec![Color32::from_gray(204), Color32::from_gray(153), Color32::from_gray(153), Color32::from_gray(204)]);
    let tex = ctx.load_texture(
        "checker",
        img,
        egui::TextureOptions { magnification: egui::TextureFilter::Nearest, minification: egui::TextureFilter::Nearest, wrap_mode: egui::TextureWrapMode::Repeat, mipmap_mode: None },
    );
    let tid = tex.id();
    ctx.data_mut(|d| d.insert_temp(id, tex));
    tid
}

/// Pen pressure from this frame's touch events (pens report a force, fingers usually don't).
struct TouchInfo {
    pressure: Option<f32>,
    finger_started: bool,
    pen_started: bool,
}

fn touch_info(ctx: &egui::Context) -> TouchInfo {
    let mut t = TouchInfo { pressure: None, finger_started: false, pen_started: false };
    ctx.input(|i| {
        for e in &i.events {
            if let egui::Event::Touch { force, phase, .. } = e {
                // Android reports a pressure for plain fingers too, so it can't tell a pen apart: ignore it there
                if let Some(f) = force.filter(|f| *f > 0.0 && !cfg!(target_os = "android")) {
                    t.pressure = Some(f);
                    if *phase == egui::TouchPhase::Start {
                        t.pen_started = true;
                    }
                } else if *phase == egui::TouchPhase::Start {
                    t.finger_started = true;
                }
            }
        }
    });
    t
}

/// A guide on the move: a new one out of a ruler (`index` None) or an existing one.
#[derive(Clone, Copy, Debug)]
pub struct GuideDrag {
    pub index: Option<usize>,
    pub vertical: bool,
    pub at: f32,
    /// Over the picture area (let go outside it and the guide goes away).
    pub inside: bool,
}

/// Snap distance in picture pixels: a few screen points, whatever the zoom.
fn snap_tolerance(view: &View, touch: bool) -> f32 {
    (if touch { 14.0 } else { 8.0 }) / view.zoom
}

/// Lines worth snapping to along one axis (x if `vertical`): guides, the canvas edges and centre.
fn snap_lines(tab: &Tab, vertical: bool) -> Vec<f32> {
    let size = if vertical { tab.doc.width } else { tab.doc.height } as f32;
    let mut v: Vec<f32> = tab.doc.guides.iter().filter(|g| g.vertical == vertical).map(|g| g.at).collect();
    v.extend([0.0, size / 2.0, size]);
    v
}

/// The nearest snap line (or grid line) to `x` within `tol`.
fn snap_axis(x: f32, lines: &[f32], grid: Option<f32>, tol: f32) -> Option<f32> {
    let mut best: Option<f32> = None;
    let mut consider = |t: f32| {
        if (t - x).abs() <= tol && best.is_none_or(|b| (t - x).abs() < (b - x).abs()) {
            best = Some(t);
        }
    };
    lines.iter().for_each(|&t| consider(t));
    if let Some(g) = grid {
        consider((x / g).round() * g);
    }
    best
}

/// A pointer position pulled onto nearby guides, edges and grid lines.
pub fn snap_point(tab: &Tab, settings: &crate::tools::Settings, p: Vec2, touch: bool) -> Vec2 {
    let tol = snap_tolerance(&tab.view, touch);
    let grid = settings.show_grid.then_some(settings.grid_size.max(1.0));
    let x = snap_axis(p.x, &snap_lines(tab, true), grid, tol).unwrap_or(p.x);
    let y = snap_axis(p.y, &snap_lines(tab, false), grid, tol).unwrap_or(p.y);
    vec2(x, y)
}

/// A whole-pixel move of a layer covering `b`, adjusted so an edge or its centre lands on a snap line.
pub fn snap_move(tab: &Tab, settings: &crate::tools::Settings, b: Rect, raw: Vec2, touch: bool) -> (i64, i64) {
    let tol = snap_tolerance(&tab.view, touch);
    let grid = settings.show_grid.then_some(settings.grid_size.max(1.0));
    let axis = |lo: f32, len: f32, d: f32, vertical: bool| -> i64 {
        let lines = snap_lines(tab, vertical);
        let mut best: Option<(f32, f32)> = None; // (distance, correction)
        for c in [lo, lo + len / 2.0, lo + len] {
            if let Some(t) = snap_axis(c + d, &lines, grid, tol) {
                let dist = (t - (c + d)).abs();
                if best.is_none_or(|(bd, _)| dist < bd) {
                    best = Some((dist, t - c));
                }
            }
        }
        best.map_or(d, |(_, moved)| moved).round() as i64
    };
    (axis(b.x as f32, b.w as f32, raw.x, true), axis(b.y as f32, b.h as f32, raw.y, false))
}

/// The guide under a screen position, if any (for picking one up with the Move tool).
fn guide_at(tab: &Tab, pos: Pos2) -> Option<usize> {
    tab.doc.guides.iter().position(|g| {
        let s = tab.view.to_screen(vec2(g.at, g.at));
        if g.vertical { (s.x - pos.x).abs() < 5.0 } else { (s.y - pos.y).abs() < 5.0 }
    })
}

/// Tick spacing in picture pixels: a round number at least `min_pts` screen points apart.
fn ruler_step(zoom: f32, min_pts: f32) -> f32 {
    let mut m = 1.0f32;
    loop {
        for s in [1.0, 2.0, 5.0] {
            if s * m * zoom >= min_pts {
                return s * m;
            }
        }
        m *= 10.0;
        if m > 1e6 {
            return m;
        }
    }
}

fn draw_rulers(ui: &egui::Ui, view: &View, full: egui::Rect, area: egui::Rect, pointer: Option<Pos2>) {
    let p = ui.painter_at(full);
    let bg = Color32::from_gray(32);
    let fg = Color32::from_gray(170);
    let top = egui::Rect::from_min_max(pos2(area.left(), full.top()), pos2(full.right(), area.top()));
    let left = egui::Rect::from_min_max(pos2(full.left(), area.top()), pos2(area.left(), full.bottom()));
    p.rect_filled(egui::Rect::from_min_max(full.min, area.min), 0.0, bg);
    p.rect_filled(top, 0.0, bg);
    p.rect_filled(left, 0.0, bg);
    let major = ruler_step(view.zoom, 64.0);
    let minor = major / if major >= 5.0 && (major / 5.0) * view.zoom >= 7.0 { 5.0 } else { 1.0 };
    let font = egui::FontId::proportional(10.0);
    // along the top
    let (x0, x1) = (view.to_canvas(top.left_top()).x, view.to_canvas(top.right_top()).x);
    let mut x = (x0 / minor).floor() * minor;
    while x <= x1 {
        let sx = view.to_screen(vec2(x, 0.0)).x;
        let is_major = (x / major).round() * major == x;
        let len = if is_major { top.height() } else { top.height() * 0.3 };
        p.vline(sx, (top.bottom() - len)..=top.bottom(), egui::Stroke::new(1.0, fg));
        if is_major {
            p.text(pos2(sx + 3.0, top.top() + 1.0), egui::Align2::LEFT_TOP, format!("{x:.0}"), font.clone(), fg);
        }
        x += minor;
    }
    // down the left
    let (y0, y1) = (view.to_canvas(left.left_top()).y, view.to_canvas(left.left_bottom()).y);
    let mut y = (y0 / minor).floor() * minor;
    while y <= y1 {
        let sy = view.to_screen(vec2(0.0, y)).y;
        let is_major = (y / major).round() * major == y;
        let len = if is_major { left.width() } else { left.width() * 0.3 };
        p.hline((left.right() - len)..=left.right(), sy, egui::Stroke::new(1.0, fg));
        if is_major {
            // digits stacked so they fit the narrow strip
            let label = format!("{y:.0}");
            for (k, ch) in label.chars().enumerate() {
                p.text(pos2(left.left() + 2.0, sy + 2.0 + k as f32 * 9.0), egui::Align2::LEFT_TOP, ch, font.clone(), fg);
            }
        }
        y += minor;
    }
    // where the pointer is
    if let Some(ptr) = pointer.filter(|q| area.contains(*q)) {
        let c = Color32::from_rgb(0, 200, 255);
        p.vline(ptr.x, top.y_range(), egui::Stroke::new(1.0, c));
        p.hline(left.x_range(), ptr.y, egui::Stroke::new(1.0, c));
    }
}

pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    let (full, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
    let ruler = if app.settings.show_rulers { if app.touch_mode { 26.0 } else { 18.0 } } else { 0.0 };
    let rect = egui::Rect::from_min_max(full.min + vec2(ruler, ruler), full.max);
    let response = ui.interact(rect, ui.id().with("canvas-area"), Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    let ppp = ctx.pixels_per_point();
    let tool = app.tool;
    let touch_mode = app.touch_mode;
    let Some(tab) = app.tabs.get_mut(app.current) else { return };
    tab.view.viewport = rect;
    if tab.view.fit_pending {
        tab.view.fit(tab.doc.width, tab.doc.height);
    }

    // ---- multi-touch: pinch zoom, two-finger pan, two/three-finger taps ----
    let touch = touch_info(&ctx);
    if matches!(tab.interaction, Interaction::Transform(_)) {
        crate::freetransform::input(tab, &ctx, &response, touch_mode);
    } else if let Some(mt) = ctx.multi_touch().filter(|m| m.num_touches >= 2) {
        if !matches!(tab.interaction, Interaction::Gesture { .. }) {
            cancel_interaction(tab);
            tab.interaction = Interaction::Gesture { started: ctx.input(|i| i.time), max_touches: mt.num_touches, moved: 0.0 };
        }
        if let Interaction::Gesture { max_touches, moved, .. } = &mut tab.interaction {
            *max_touches = (*max_touches).max(mt.num_touches);
            *moved += mt.translation_delta.length() + (mt.zoom_delta - 1.0).abs() * 200.0;
        }
        let z = tab.view.zoom * mt.zoom_delta;
        tab.view.set_zoom(z, Some(mt.center_pos));
        tab.view.center -= mt.translation_delta / tab.view.zoom;
    } else if let Interaction::Gesture { started, max_touches, moved } = tab.interaction {
        // all fingers lifted?
        if !ctx.input(|i| i.any_touches()) {
            tab.interaction = Interaction::None;
            let quick = ctx.input(|i| i.time) - started < 0.35 && moved < 20.0;
            if quick && max_touches == 2 {
                app.undo();
            } else if quick && max_touches >= 3 {
                app.redo();
            }
            return;
        }
    }
    let gesturing = matches!(tab.interaction, Interaction::Gesture { .. });

    // ---- guides: drag one out of a ruler; let go off the picture to remove it ----
    if ruler > 0.0 {
        let top = egui::Rect::from_min_max(pos2(rect.left(), full.top()), pos2(full.right(), rect.top()));
        let left = egui::Rect::from_min_max(pos2(full.left(), rect.top()), pos2(rect.left(), full.bottom()));
        for (r, vertical, name) in [(top, false, "ruler-top"), (left, true, "ruler-left")] {
            let resp = ui.interact(r, ui.id().with(name), Sense::drag()).on_hover_cursor(if vertical { egui::CursorIcon::ResizeHorizontal } else { egui::CursorIcon::ResizeVertical });
            if resp.drag_started() {
                tab.guide_drag = Some(GuideDrag { index: None, vertical, at: 0.0, inside: false });
            }
        }
    }
    if let Some(g) = tab.guide_drag.as_mut() {
        if let Some(ptr) = ctx.pointer_latest_pos() {
            let c = tab.view.to_canvas(ptr);
            g.at = (if g.vertical { c.x } else { c.y }).round();
            g.inside = rect.contains(ptr);
        }
        ctx.set_cursor_icon(if g.vertical { egui::CursorIcon::ResizeHorizontal } else { egui::CursorIcon::ResizeVertical });
        if !ctx.input(|i| i.pointer.any_down()) {
            let g = tab.guide_drag.take().expect("guide drag");
            let size = if g.vertical { tab.doc.width } else { tab.doc.height } as f32;
            let keep = g.inside && (0.0..=size).contains(&g.at);
            let before = tab.doc.clone();
            let guide = brightwork_core::document::Guide { vertical: g.vertical, at: g.at };
            let label = match (g.index, keep) {
                (Some(i), true) if i < tab.doc.guides.len() => {
                    tab.doc.guides[i] = guide;
                    Some("Move guide")
                }
                (Some(i), false) if i < tab.doc.guides.len() => {
                    tab.doc.guides.remove(i);
                    Some("Remove guide")
                }
                (None, true) => {
                    tab.doc.guides.push(guide);
                    Some("Add guide")
                }
                _ => None,
            };
            if let Some(l) = label {
                tab.commit(l, before);
            }
        }
        ctx.request_repaint();
    }
    let guiding = tab.guide_drag.is_some();
    if tool == Tool::Move && !guiding && response.hovered() {
        if let Some(i) = response.hover_pos().and_then(|p| guide_at(tab, p)) {
            ctx.set_cursor_icon(if tab.doc.guides[i].vertical { egui::CursorIcon::ResizeHorizontal } else { egui::CursorIcon::ResizeVertical });
        }
    }

    // ---- mouse wheel: notches zoom around the cursor, trackpad scrolling pans ----
    if response.hovered() && !gesturing {
        let mut zoom_by = 1.0;
        let mut pan = Vec2::ZERO;
        ctx.input(|i| {
            for e in &i.events {
                if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = e {
                    match unit {
                        egui::MouseWheelUnit::Point if !modifiers.command => pan += *delta,
                        _ => zoom_by *= 1.15f32.powf(delta.y.signum() * delta.y.abs().min(3.0)),
                    }
                }
            }
            zoom_by *= i.zoom_delta(); // trackpad pinch and ctrl+scroll
        });
        if zoom_by != 1.0 {
            let z = tab.view.zoom * zoom_by;
            tab.view.set_zoom(z, response.hover_pos());
        }
        tab.view.center -= pan / tab.view.zoom;
    }

    // ---- which input drives what ----
    let space = ctx.input(|i| i.key_down(egui::Key::Space)) && !ctx.egui_wants_keyboard_input();
    let middle = ctx.input(|i| i.pointer.middle_down());
    let finger_pans = app.settings.fingers_pan && touch.finger_started;
    let pressure = touch.pressure.unwrap_or(1.0);
    let secondary = ctx.input(|i| i.pointer.secondary_down() || i.pointer.button_released(egui::PointerButton::Secondary));

    if !gesturing && !guiding {
        if response.drag_started() && (tool == Tool::Hand || space || middle || finger_pans) {
            cancel_interaction(tab);
            tab.interaction = Interaction::Pan;
        }
        if matches!(tab.interaction, Interaction::Pan) {
            tab.view.center -= response.drag_delta() / tab.view.zoom;
            if !response.dragged() {
                tab.interaction = Interaction::None;
            }
        } else if !app.transforming() {
            tool_input(app, &ctx, &response, pressure, secondary);
        }
    }

    // ---- draw ----
    let Some(tab) = app.tabs.get_mut(app.current) else { return };
    // The live effect preview replaces the active layer for display only.
    let preview_doc;
    let shown = if let Some((_, layer)) = &tab.preview {
        let mut d = tab.doc.clone();
        d.active_layer_mut().pixels = layer.clone();
        preview_doc = d;
        &preview_doc
    } else {
        &tab.doc
    };
    tab.display.sync(shown);
    let view = tab.view.clone();
    let origin = view.to_screen(Vec2::ZERO);
    let canvas_rect = egui::Rect::from_min_size(origin, vec2(tab.doc.width as f32, tab.doc.height as f32) * view.zoom);
    painter.rect_filled(canvas_rect.expand(1.0), 0.0, Color32::from_gray(20));
    let cell = 8.0;
    let uv = egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(canvas_rect.width() / cell / 2.0, canvas_rect.height() / cell / 2.0));
    painter.image(checker(&ctx), canvas_rect, uv, Color32::WHITE);
    tab.display.paint(&ctx, &painter, origin, view.zoom, ppp);
    if view.zoom >= 12.0 {
        pixel_grid(&painter, &view, tab.doc.width, tab.doc.height);
    }
    // the grid, when it's on and not too dense to see
    let gs = app.settings.grid_size.max(1.0);
    if app.settings.show_grid && gs * view.zoom >= 6.0 {
        let c = Color32::from_rgba_unmultiplied(255, 255, 255, 60);
        let vis = canvas_rect.intersect(rect);
        let (a, b) = (view.to_canvas(vis.min), view.to_canvas(vis.max));
        let mut x = (a.x / gs).ceil() * gs;
        while x <= b.x {
            painter.vline(view.to_screen(vec2(x, 0.0)).x, vis.y_range(), egui::Stroke::new(1.0, c));
            x += gs;
        }
        let mut y = (a.y / gs).ceil() * gs;
        while y <= b.y {
            painter.hline(vis.x_range(), view.to_screen(vec2(0.0, y)).y, egui::Stroke::new(1.0, c));
            y += gs;
        }
    }
    // guides (the one being dragged shows where it's going)
    let guide_col = Color32::from_rgb(0, 200, 255);
    for (i, g) in tab.doc.guides.iter().enumerate() {
        if tab.guide_drag.is_some_and(|d| d.index == Some(i)) {
            continue;
        }
        let s = view.to_screen(vec2(g.at, g.at));
        if g.vertical { painter.vline(s.x, rect.y_range(), egui::Stroke::new(1.0, guide_col)) } else { painter.hline(rect.x_range(), s.y, egui::Stroke::new(1.0, guide_col)) };
    }
    if let Some(g) = tab.guide_drag.filter(|g| g.inside) {
        let s = view.to_screen(vec2(g.at, g.at));
        let st = egui::Stroke::new(1.5, guide_col);
        if g.vertical { painter.vline(s.x, rect.y_range(), st) } else { painter.hline(rect.x_range(), s.y, st) };
    }
    draw_selection(tab, &painter, &ctx);
    draw_interaction(tab, &painter, touch_mode);
    crate::freetransform::draw(tab, &painter, touch_mode);
    if let Interaction::Shape { from, to } = &tab.interaction {
        let pts: Vec<Pos2> = shapes::outline(&app.settings.shape, (from.x, from.y), (to.x, to.y), 0.0).into_iter().map(|(x, y)| tab.view.to_screen(vec2(x, y))).collect();
        if pts.len() >= 2 {
            let closed = !matches!(app.settings.shape, ShapeKind::Line | ShapeKind::Arrow { .. });
            let mk = |st: Line| if closed { egui::Shape::closed_line(pts.clone(), st) } else { egui::Shape::line(pts.clone(), st) };
            painter.add(mk(Line::new(3.0, Color32::from_black_alpha(160))));
            painter.add(mk(Line::new(1.5, Color32::WHITE)));
        }
    }
    if app.tool == Tool::Pen {
        crate::pen::draw_overlay(tab, &painter, &tab.view, response.hover_pos());
    }
    if let Some(hover) = response.hover_pos() {
        draw_cursor(app, &painter, hover, &ctx);
    }
    if ruler > 0.0 {
        if let Some(t) = app.tab() {
            draw_rulers(ui, &t.view, full, rect, ctx.pointer_latest_pos());
        }
    }
    if matches!(app.tab().map(|t| &t.interaction), Some(Interaction::Stroke(_) | Interaction::Transform(_) | Interaction::Moving { .. } | Interaction::Selecting { .. })) {
        ctx.request_repaint();
    }
}

/// Abandon what's in progress (a second finger landed mid-stroke, a tool switch, Escape).
pub fn cancel_interaction(tab: &mut Tab) {
    match std::mem::replace(&mut tab.interaction, Interaction::None) {
        Interaction::Stroke(s) => s.cancel(tab),
        Interaction::Pen(w) => crate::pen::cancel(tab, w),
        Interaction::Transform(ft) => {
            tab.interaction = Interaction::Transform(ft);
            crate::freetransform::cancel(tab);
        }
        Interaction::Moving { original, .. } => {
            tab.doc.active_layer_mut().pixels = original;
            tab.display.invalidate_all();
        }
        _ => {}
    }
}

fn clip_point(v: Vec2) -> (f32, f32) {
    (v.x, v.y)
}

fn tool_input(app: &mut App, ctx: &egui::Context, response: &egui::Response, pressure: f32, secondary: bool) {
    let tool = app.tool;
    let primary = app.primary;
    let secondary_color = app.secondary;
    let Some(pos) = response.interact_pointer_pos().or(response.hover_pos()) else { return };
    let idx = app.current;
    let mut p = app.tabs[idx].view.to_canvas(pos);
    // (tools that pick something up look under the real pointer; only what they place snaps)
    let raw = p;
    if app.settings.snap && matches!(tool, Tool::RectSelect | Tool::EllipseSelect | Tool::Crop | Tool::Shape | Tool::Gradient | Tool::Text | Tool::Pen) {
        p = snap_point(&app.tabs[idx], &app.settings, p, app.touch_mode);
    }

    // all pointer positions this frame, for smooth strokes at high input rates
    let moves: Vec<Vec2> = ctx.input(|i| {
        i.events.iter().filter_map(|e| if let egui::Event::PointerMoved(m) = e { Some(*m) } else { None }).collect::<Vec<_>>()
    })
    .into_iter()
    .map(|m| app.tabs[idx].view.to_canvas(m))
    .collect();

    match tool {
        Tool::Heal | Tool::Retouch => {
            if response.drag_started() || (response.clicked() && !matches!(app.tabs[idx].interaction, Interaction::Stroke(_))) {
                if app.layer_locked() {
                    return;
                }
                let st = &app.settings;
                let (kind, size, hardness, label) = if tool == Tool::Heal {
                    (RetouchKind::SpotHeal, st.heal_size, 0.6, "Spot healing")
                } else {
                    let m = st.retouch_mode;
                    let label = match m {
                        RetouchMode::Dodge => "Dodge",
                        RetouchMode::Burn => "Burn",
                        RetouchMode::Sponge => "Sponge",
                        RetouchMode::Smudge => "Smudge",
                        RetouchMode::Blur => "Blur brush",
                        RetouchMode::Sharpen => "Sharpen brush",
                    };
                    (st.retouch[m as usize].clone(), st.retouch_size, st.retouch_hardness, label)
                };
                let tab = &mut app.tabs[idx];
                let selection = tab.doc.selection.clone();
                let Some(mut stroke) = ActiveStroke::begin(tab, false, label, |px| Painter::Retouch(RetouchStroke::begin(kind, size, hardness, 0.15, px, selection))) else { return };
                let start = ctx.input(|i| i.pointer.press_origin()).map_or(p, |o| tab.view.to_canvas(o));
                stroke.to(tab, start.x, start.y, pressure);
                tab.interaction = Interaction::Stroke(Box::new(stroke));
            }
            let tab = &mut app.tabs[idx];
            match std::mem::replace(&mut tab.interaction, Interaction::None) {
                Interaction::Stroke(mut s) => {
                    for m in moves.iter().chain(std::iter::once(&p)) {
                        s.to(tab, m.x, m.y, pressure);
                    }
                    tab.interaction = Interaction::Stroke(s);
                }
                other => tab.interaction = other,
            }
            if !response.dragged() && !response.drag_started() {
                finish_stroke(tab);
            }
        }
        Tool::Brush | Tool::Eraser | Tool::Clone => {
            if response.drag_started() || (response.clicked() && !matches!(app.tabs[idx].interaction, Interaction::Stroke(_))) {
                if app.lock_only() || (!app.paints_mask() && app.no_pixels()) {
                    return;
                }
                let mut brush: Brush = match tool {
                    Tool::Brush => app.settings.brush.clone(),
                    Tool::Eraser => app.settings.eraser.clone(),
                    _ => app.settings.clone.clone(),
                };
                if tool == Tool::Brush {
                    brush.color = if secondary { secondary_color } else { primary };
                }
                if tool == Tool::Eraser {
                    brush.mode = BrushMode::Erase;
                }
                if tool == Tool::Clone {
                    if app.settings.clone_pick_source || ctx.input(|i| i.modifiers.alt) {
                        app.settings.clone_source = Some((p.x, p.y));
                        app.settings.clone_pick_source = false;
                        app.settings.clone_offset = None;
                        app.say("Clone source set. Now paint where you want the copy.");
                        return;
                    }
                    let Some(src) = app.settings.clone_source else {
                        app.error("Set a source first: press \"Set source\" and tap the spot to copy from (or Alt+click).");
                        return;
                    };
                    let off = *app.settings.clone_offset.get_or_insert(((src.0 - p.x).round() as i32, (src.1 - p.y).round() as i32));
                    brush.mode = BrushMode::Clone { dx: off.0, dy: off.1 };
                }
                let on_mask = app.paints_mask();
                if on_mask {
                    // on a mask: the brush paints grey (white shows, black hides); the eraser restores (white)
                    let g = |c: [u8; 4]| {
                        let v = brightwork_core::color::luma(c[0], c[1], c[2]).round().clamp(0.0, 255.0) as u8;
                        [v, v, v, 255]
                    };
                    brush.color = if tool == Tool::Eraser { [255, 255, 255, 255] } else { g(brush.color) };
                    if tool == Tool::Eraser {
                        brush.mode = BrushMode::Paint;
                    }
                }
                let label = match (tool, on_mask) {
                    (_, true) => "Paint mask",
                    (Tool::Brush, _) => "Brush",
                    (Tool::Eraser, _) => "Eraser",
                    _ => "Clone stamp",
                };
                let tab = &mut app.tabs[idx];
                let selection = tab.doc.selection.clone();
                let Some(mut stroke) = ActiveStroke::begin(tab, on_mask, label, |px| Painter::Paint(Stroke::begin(brush, px, selection))) else { return };
                // start where the finger or pen went down, not where the drag was first noticed
                let start = ctx.input(|i| i.pointer.press_origin()).map_or(p, |o| tab.view.to_canvas(o));
                stroke.to(tab, start.x, start.y, pressure);
                tab.interaction = Interaction::Stroke(Box::new(stroke));
            }
            let tab = &mut app.tabs[idx];
            // the stroke needs the tab mutably too, so take it out while drawing
            match std::mem::replace(&mut tab.interaction, Interaction::None) {
                Interaction::Stroke(mut s) => {
                    for m in moves.iter().chain(std::iter::once(&p)) {
                        s.to(tab, m.x, m.y, pressure);
                    }
                    tab.interaction = Interaction::Stroke(s);
                }
                other => tab.interaction = other,
            }
            if !response.dragged() && !response.drag_started() {
                finish_stroke(tab);
            }
        }
        Tool::RectSelect | Tool::EllipseSelect | Tool::Lasso => {
            let tab = &mut app.tabs[idx];
            if response.drag_started() {
                tab.interaction = Interaction::Selecting { start: p, now: p, points: vec![clip_point(p)] };
            }
            if let Interaction::Selecting { now, points, start } = &mut tab.interaction {
                *now = p;
                if tool == Tool::Lasso {
                    for m in &moves {
                        if points.last().is_none_or(|l| (l.0 - m.x).abs() + (l.1 - m.y).abs() > 1.0) {
                            points.push(clip_point(*m));
                        }
                    }
                }
                // shift keeps squares and circles
                if tool != Tool::Lasso && ctx.input(|i| i.modifiers.shift) {
                    let d = (*now - *start).abs().max_elem();
                    *now = *start + vec2(d.copysign(now.x - start.x), d.copysign(now.y - start.y));
                }
            }
            if response.drag_stopped() {
                if let Interaction::Selecting { start, now, points } = std::mem::replace(&mut tab.interaction, Interaction::None) {
                    let (w, h) = (tab.doc.width, tab.doc.height);
                    let shape = match tool {
                        Tool::RectSelect => selection::rect(w, h, Rect::from_f32_clipped(start.x.round(), start.y.round(), now.x.round(), now.y.round(), w, h)),
                        Tool::EllipseSelect => selection::ellipse(w, h, start.x, start.y, now.x, now.y),
                        _ => selection::polygon(w, h, &points),
                    };
                    commit_selection(app, shape);
                }
            } else if response.clicked() {
                // a tap without dragging clears the selection (in "new" mode)
                if app.settings.select_mode == selection::Combine::Replace {
                    app.deselect();
                }
            }
        }
        Tool::MagicWand => {
            if response.clicked() && in_canvas(&app.tabs[idx], p) {
                let tab = &app.tabs[idx];
                let img = tab.doc.active_layer().pixels.clone();
                let shape = selection::magic_wand(&img, p.x as u32, p.y as u32, app.settings.wand_tolerance, app.settings.wand_contiguous);
                commit_selection(app, shape);
            }
        }
        Tool::Eyedropper => {
            if (response.clicked() || response.dragged()) && in_canvas(&app.tabs[idx], p) {
                let tab = &app.tabs[idx];
                let src = if app.settings.pick_all_layers { tab.display.composite().clone() } else { (*tab.doc.active_layer().pixels).clone() };
                if let Some(c) = paint::pick_color(&src, p.x as u32, p.y as u32, app.settings.pick_radius) {
                    if secondary {
                        app.secondary = c;
                    } else {
                        app.primary = c;
                    }
                }
            }
        }
        Tool::Fill => {
            if response.clicked() && in_canvas(&app.tabs[idx], p) {
                if app.layer_locked() {
                    return;
                }
                let color = if secondary { secondary_color } else { primary };
                let (tol, contiguous, all) = (app.settings.fill_tolerance, app.settings.fill_contiguous, app.settings.fill_all_layers);
                let tab = &mut app.tabs[idx];
                let sample = if all { tab.display.composite().clone() } else { (*tab.doc.active_layer().pixels).clone() };
                let before = tab.doc.clone();
                let sel = tab.doc.selection.clone();
                let r = paint::fill(tab.doc.active_layer_mut().pixels_mut(), &sample, p.x as u32, p.y as u32, color, 1.0, tol, contiguous, sel.as_deref());
                if !r.is_empty() && (before.active_layer().vector.is_some() || before.active_layer().text.is_some()) {
                    // a shape or text layer: keep the whole state, so undo brings the shapes back
                    tab.commit("Fill", before);
                } else if !r.is_empty() {
                    let id = tab.doc.active_layer().id;
                    let old = crop_image(&before.active_layer().pixels, r);
                    let new = crop_image(&tab.doc.active_layer().pixels, r);
                    tab.history.record_pixels("Fill", id, r, old, new);
                    tab.display.invalidate(r);
                }
            }
        }
        Tool::Gradient => {
            let tab = &mut app.tabs[idx];
            if response.drag_started() {
                tab.interaction = Interaction::Gradient { from: p, to: p };
            }
            if let Interaction::Gradient { to, from } = &mut tab.interaction {
                *to = p;
                if ctx.input(|i| i.modifiers.shift) {
                    // snap to 45°
                    let d = *to - *from;
                    let a = (d.y.atan2(d.x) / std::f32::consts::FRAC_PI_4).round() * std::f32::consts::FRAC_PI_4;
                    *to = *from + vec2(a.cos(), a.sin()) * d.length();
                }
            }
            if response.drag_stopped() {
                if let Interaction::Gradient { from, to } = std::mem::replace(&mut tab.interaction, Interaction::None) {
                    if (to - from).length() < 2.0 || app.layer_locked() {
                        return;
                    }
                    let b = if app.settings.gradient_to_transparent { [primary[0], primary[1], primary[2], 0] } else { secondary_color };
                    let shape = app.settings.gradient;
                    app.edit("Gradient", |d| {
                        let sel = d.selection.clone();
                        paint::gradient(d.active_layer_mut().pixels_mut(), (from.x, from.y), (to.x, to.y), primary, b, shape, 1.0, sel.as_deref());
                        Ok(true)
                    });
                }
            }
        }
        Tool::Shape => {
            let tab = &mut app.tabs[idx];
            if response.drag_started() {
                let start = ctx.input(|i| i.pointer.press_origin()).map_or(p, |o| tab.view.to_canvas(o));
                tab.interaction = Interaction::Shape { from: start, to: p };
            }
            let line_like = matches!(app.settings.shape, ShapeKind::Line | ShapeKind::Arrow { .. });
            let tab = &mut app.tabs[idx];
            if let Interaction::Shape { from, to } = &mut tab.interaction {
                *to = p;
                if ctx.input(|i| i.modifiers.shift) {
                    let d = *to - *from;
                    if line_like {
                        let a = (d.y.atan2(d.x) / std::f32::consts::FRAC_PI_4).round() * std::f32::consts::FRAC_PI_4;
                        *to = *from + vec2(a.cos(), a.sin()) * d.length();
                    } else {
                        // square / circle
                        let m = d.x.abs().max(d.y.abs());
                        *to = *from + vec2(m.copysign(d.x), m.copysign(d.y));
                    }
                }
            }
            if response.drag_stopped() {
                if let Interaction::Shape { from, to } = std::mem::replace(&mut tab.interaction, Interaction::None) {
                    if (to - from).length() < 2.0 {
                        return;
                    }
                    let st = &app.settings;
                    let style = ShapeStyle {
                        fill: (st.shape_fill || line_like && !st.shape_stroke).then_some(primary),
                        stroke: st.shape_stroke.then_some((if line_like && !st.shape_fill { primary } else { secondary_color }, st.shape_stroke_width)),
                    };
                    let style = if line_like { ShapeStyle { fill: None, stroke: Some((primary, st.shape_stroke_width)) } } else { style };
                    if style.fill.is_none() && style.stroke.is_none() {
                        app.error("Turn on Fill or Outline for the shape.");
                        return;
                    }
                    let kind = st.shape.clone();
                    let name = shape_name(&kind);
                    // an editable vector shape on its own layer (the Pen tool's Edit mode reshapes it)
                    let stroke = style.stroke.map(|(color, width)| brightwork_core::vector::VStroke { color, width, cap: brightwork_core::vector::LineCap::Butt, join: brightwork_core::vector::LineJoin::Miter });
                    let mut shape = brightwork_core::vector::VShape::from_kind(&kind, (from.x, from.y), (to.x, to.y), 0.0, style.fill, stroke);
                    shape.name = name.to_string();
                    app.edit("Shape", |d| {
                        let vl = brightwork_core::vector::VectorLayer { shapes: vec![shape] };
                        let (w, h) = (d.width, d.height);
                        d.add_layer(brightwork_core::Layer::vector(name, vl, w, h));
                        Ok(true)
                    });
                }
            }
        }
        Tool::Move => {
            let snap = app.settings.snap;
            let tab = &mut app.tabs[idx];
            if response.drag_started() {
                if let Some(i) = guide_at(tab, pos) {
                    let g = tab.doc.guides[i];
                    tab.guide_drag = Some(GuideDrag { index: Some(i), vertical: g.vertical, at: g.at, inside: true });
                    return;
                }
                let picks = tab.doc.picks();
                tab.move_bounds = snap.then(|| picks.iter().filter_map(|&i| brightwork_core::transform::shown_bounds(&tab.doc, i)).reduce(|a, b| a.union(&b))).flatten();
                if picks.iter().any(|&i| tab.doc.block_locked(i)) {
                    app.layer_locked();
                    return;
                }
                tab.interaction = Interaction::Moving { start: p, original: tab.doc.active_layer().pixels.clone(), offset: (0, 0), shown: (0, 0) };
                // (a group, or several picked layers, move when you let go; no live preview)
            }
            let snapped = match (&tab.interaction, tab.move_bounds) {
                (Interaction::Moving { start, .. }, Some(b)) => Some(snap_move(tab, &app.settings, b, p - *start, app.touch_mode)),
                _ => None,
            };
            let tab = &mut app.tabs[idx];
            if let Interaction::Moving { start, original, offset, shown } = &mut tab.interaction {
                *offset = snapped.unwrap_or(((p.x - start.x).round() as i64, (p.y - start.y).round() as i64));
                if *offset != *shown && !tab.doc.active_layer().is_group && tab.doc.picks().len() == 1 {
                    *shown = *offset;
                    let mut out = RgbaImage::new(tab.doc.width, tab.doc.height);
                    image::imageops::replace(&mut out, original.as_ref(), offset.0, offset.1);
                    tab.doc.active_layer_mut().pixels = Arc::new(out);
                    tab.display.invalidate_all();
                }
            }
            if response.drag_stopped() {
                if let Interaction::Moving { original, offset, .. } = std::mem::replace(&mut tab.interaction, Interaction::None) {
                    if offset != (0, 0) && (tab.doc.active_layer().is_group || tab.doc.picks().len() > 1) {
                        let before = tab.doc.clone();
                        let label = if tab.doc.picks().len() > 1 { "Move layers" } else { "Move group" };
                        brightwork_core::transform::offset_picked(&mut tab.doc, offset.0, offset.1);
                        tab.commit(label, before);
                    } else if offset != (0, 0) {
                        let mut before = tab.doc.clone();
                        before.active_layer_mut().pixels = original;
                        // a text layer moves its words, a vector layer its shapes (both stay editable)
                        let (w, h) = (tab.doc.width, tab.doc.height);
                        let (dx, dy) = (offset.0 as f32, offset.1 as f32);
                        tab.doc.active_layer_mut().map_text(|q| (q.0 + dx, q.1 + dy), Some(1.0), w, h);
                        if let Some(vl) = tab.doc.active_layer_mut().vector.as_mut() {
                            let (dx, dy) = (offset.0 as f32, offset.1 as f32);
                            for sh in &mut vl.shapes {
                                sh.transform(|q| (q.0 + dx, q.1 + dy));
                            }
                            tab.doc.active_layer_mut().render_vector();
                        }
                        tab.commit("Move layer", before);
                    }
                }
            }
        }
        Tool::Crop => crop_input(app, ctx, response, p),
        Tool::Pen => crate::pen::input(app, ctx, response, p, raw),
        Tool::Text => {
            if response.clicked() {
                app.text_at(raw, p);
            }
        }
        Tool::Hand => {}
    }
}

fn shape_name(k: &ShapeKind) -> &'static str {
    match k {
        ShapeKind::Rectangle => "Rectangle",
        ShapeKind::RoundedRectangle { .. } => "Rounded rectangle",
        ShapeKind::Ellipse => "Ellipse",
        ShapeKind::Line => "Line",
        ShapeKind::Arrow { .. } => "Arrow",
        ShapeKind::Polygon { .. } => "Polygon",
        ShapeKind::Star { .. } => "Star",
    }
}

fn in_canvas(tab: &Tab, p: Vec2) -> bool {
    p.x >= 0.0 && p.y >= 0.0 && p.x < tab.doc.width as f32 && p.y < tab.doc.height as f32
}

fn finish_stroke(tab: &mut Tab) {
    if let Interaction::Stroke(s) = std::mem::replace(&mut tab.interaction, Interaction::None) {
        s.finish(tab);
    }
}

fn commit_selection(app: &mut App, shape: image::GrayImage) {
    let (mode, feather) = (app.settings.select_mode, app.settings.feather);
    let shape = if feather > 0.0 { selection::feather(&shape, feather) } else { shape };
    app.edit("Select", |d| {
        let new = selection::combine(d.selection.as_deref(), shape, mode);
        d.selection = new.map(Arc::new);
        Ok(true)
    });
}

pub fn handle_size(touch: bool) -> f32 {
    if touch { 22.0 } else { 9.0 }
}

fn crop_input(app: &mut App, ctx: &egui::Context, response: &egui::Response, p: Vec2) {
    let touch = app.touch_mode;
    let ratio = app.settings.crop_ratio;
    let idx = app.current;
    let tab = &mut app.tabs[idx];
    let (w, h) = (tab.doc.width as f32, tab.doc.height as f32);
    if !matches!(tab.interaction, Interaction::Crop { .. }) {
        tab.interaction = Interaction::Crop { rect: [0.0, 0.0, w, h], drag: None };
    }
    let view = tab.view.clone();
    let Interaction::Crop { rect, drag } = &mut tab.interaction else { return };
    if response.drag_started() {
        let Some(pos) = response.interact_pointer_pos() else { return };
        let hs = handle_size(touch) * 1.5;
        let corners = [rect[0], rect[1], rect[2], rect[3]];
        let s0 = view.to_screen(vec2(corners[0], corners[1]));
        let s1 = view.to_screen(vec2(corners[2], corners[3]));
        let near = |a: f32, b: f32| (a - b).abs() <= hs;
        let hx = if near(pos.x, s0.x) { -1 } else if near(pos.x, s1.x) { 1 } else { 0 };
        let hy = if near(pos.y, s0.y) { -1 } else if near(pos.y, s1.y) { 1 } else { 0 };
        let inside = pos.x > s0.x && pos.x < s1.x && pos.y > s0.y && pos.y < s1.y;
        let handle = if hx != 0 || hy != 0 {
            CropHandle::Edge(hx, hy)
        } else if inside {
            CropHandle::Move
        } else {
            // start a fresh crop box from here
            *rect = [p.x, p.y, p.x, p.y];
            CropHandle::Edge(1, 1)
        };
        *drag = Some((handle, p, *rect));
    }
    if let Some((handle, start, orig)) = *drag {
        let d = p - start;
        let mut r = orig;
        match handle {
            CropHandle::Move => {
                let (bw, bh) = (orig[2] - orig[0], orig[3] - orig[1]);
                r[0] = (orig[0] + d.x).clamp(0.0, w - bw);
                r[1] = (orig[1] + d.y).clamp(0.0, h - bh);
                r[2] = r[0] + bw;
                r[3] = r[1] + bh;
            }
            CropHandle::Edge(hx, hy) => {
                if hx < 0 {
                    r[0] = (orig[0] + d.x).clamp(0.0, orig[2] - 1.0);
                }
                if hx > 0 {
                    r[2] = (orig[2] + d.x).clamp(orig[0] + 1.0, w);
                }
                if hy < 0 {
                    r[1] = (orig[1] + d.y).clamp(0.0, orig[3] - 1.0);
                }
                if hy > 0 {
                    r[3] = (orig[3] + d.y).clamp(orig[1] + 1.0, h);
                }
                let fixed = ratio.or_else(|| ctx.input(|i| i.modifiers.shift).then_some((orig[2] - orig[0], orig[3] - orig[1])));
                if let Some((rw, rh)) = fixed.filter(|(a, b)| *a > 0.0 && *b > 0.0) {
                    let want = rw / rh;
                    let (bw, bh) = (r[2] - r[0], r[3] - r[1]);
                    if bw / bh > want {
                        let nw = bh * want;
                        if hx < 0 { r[0] = r[2] - nw } else { r[2] = r[0] + nw }
                    } else {
                        let nh = bw / want;
                        if hy < 0 { r[1] = r[3] - nh } else { r[3] = r[1] + nh }
                    }
                }
            }
        }
        *rect = [r[0].round(), r[1].round(), r[2].round(), r[3].round()];
        if response.drag_stopped() || !response.dragged() {
            *drag = None;
        }
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Enter)) && !ctx.egui_wants_keyboard_input() {
        apply_crop(app);
    }
}

/// The crop box in progress, as a canvas rectangle.
pub fn crop_rect(tab: &Tab) -> Option<Rect> {
    if let Interaction::Crop { rect, .. } = &tab.interaction {
        let r = Rect::from_f32_clipped(rect[0], rect[1], rect[2], rect[3], tab.doc.width, tab.doc.height);
        (!r.is_empty()).then_some(r)
    } else {
        None
    }
}

pub fn apply_crop(app: &mut App) {
    let Some(r) = app.tab().and_then(crop_rect) else { return };
    if let Some(t) = app.tab_mut() {
        t.interaction = Interaction::None;
    }
    if r != app.tab().map(|t| t.doc.bounds()).unwrap_or_default() {
        app.crop_to(r);
    }
}

fn pixel_grid(painter: &egui::Painter, view: &View, w: u32, h: u32) {
    let clip = painter.clip_rect();
    let a = view.to_canvas(clip.min);
    let b = view.to_canvas(clip.max);
    let stroke = Line::new(1.0, Color32::from_black_alpha(40));
    for x in (a.x.floor().max(0.0) as u32)..=(b.x.ceil().min(w as f32) as u32) {
        let s = view.to_screen(vec2(x as f32, 0.0)).x;
        painter.vline(s, view.to_screen(vec2(0.0, 0.0)).y..=view.to_screen(vec2(0.0, h as f32)).y, stroke);
    }
    for y in (a.y.floor().max(0.0) as u32)..=(b.y.ceil().min(h as f32) as u32) {
        let s = view.to_screen(vec2(0.0, y as f32)).y;
        painter.hline(view.to_screen(vec2(0.0, 0.0)).x..=view.to_screen(vec2(w as f32, 0.0)).x, s, stroke);
    }
}

fn draw_selection(tab: &mut Tab, painter: &egui::Painter, ctx: &egui::Context) {
    let Some(sel) = tab.doc.selection.clone() else {
        tab.outline = None;
        return;
    };
    let key = Arc::as_ptr(&sel) as usize;
    if tab.outline.as_ref().is_none_or(|(k, _)| *k != key) {
        tab.outline = Some((key, selection::outline(&sel)));
    }
    let view = &tab.view;
    let (_, segs) = tab.outline.as_ref().unwrap();
    let t = ctx.input(|i| i.time) as f32;
    if segs.len() > 40_000 {
        // too detailed to draw every edge: show its bounds
        if let Some(b) = selection::bounds(&sel) {
            let r = egui::Rect::from_min_max(view.to_screen(vec2(b.x as f32, b.y as f32)), view.to_screen(vec2(b.right() as f32, b.bottom() as f32)));
            painter.rect_stroke(r, 0.0, Line::new(1.0, Color32::WHITE), egui::StrokeKind::Middle);
        }
        return;
    }
    let clip = painter.clip_rect();
    let offset = (t * 8.0) % 8.0;
    let mut black = vec![];
    for [a, b] in segs {
        let (pa, pb) = (view.to_screen(vec2(a.0 as f32, a.1 as f32)), view.to_screen(vec2(b.0 as f32, b.1 as f32)));
        if !clip.intersects(egui::Rect::from_two_pos(pa, pb).expand(1.0)) {
            continue;
        }
        painter.line_segment([pa, pb], Line::new(1.0, Color32::WHITE));
        black.push((pa, pb));
    }
    for (pa, pb) in black {
        painter.extend(egui::Shape::dashed_line_with_offset(&[pa, pb], Line::new(1.0, Color32::BLACK), &[4.0], &[4.0], offset));
    }
    ctx.request_repaint_after(std::time::Duration::from_millis(80));
}

fn draw_interaction(tab: &Tab, painter: &egui::Painter, touch: bool) {
    let view = &tab.view;
    let white = Line::new(1.5, Color32::WHITE);
    let dark = Line::new(3.0, Color32::from_black_alpha(160));
    match &tab.interaction {
        Interaction::Selecting { start, now, points } => {
            let (a, b) = (view.to_screen(*start), view.to_screen(*now));
            if points.len() > 2 && (b - a).length() > 0.0 && points.len() as f32 > 2.0 {
                let pts: Vec<Pos2> = points.iter().map(|p| view.to_screen(vec2(p.0, p.1))).collect();
                if pts.len() > 2 {
                    painter.add(egui::Shape::line(pts.clone(), dark));
                    painter.add(egui::Shape::line(pts, white));
                    return;
                }
            }
            let r = egui::Rect::from_two_pos(a, b);
            painter.rect_stroke(r, 0.0, dark, egui::StrokeKind::Middle);
            painter.rect_stroke(r, 0.0, white, egui::StrokeKind::Middle);
        }
        Interaction::Crop { rect, .. } => {
            let r = egui::Rect::from_min_max(view.to_screen(vec2(rect[0], rect[1])), view.to_screen(vec2(rect[2], rect[3])));
            let all = painter.clip_rect();
            let shade = Color32::from_black_alpha(150);
            painter.rect_filled(egui::Rect::from_min_max(all.min, pos2(all.max.x, r.min.y)), 0.0, shade);
            painter.rect_filled(egui::Rect::from_min_max(pos2(all.min.x, r.max.y), all.max), 0.0, shade);
            painter.rect_filled(egui::Rect::from_min_max(pos2(all.min.x, r.min.y), pos2(r.min.x, r.max.y)), 0.0, shade);
            painter.rect_filled(egui::Rect::from_min_max(pos2(r.max.x, r.min.y), pos2(all.max.x, r.max.y)), 0.0, shade);
            painter.rect_stroke(r, 0.0, white, egui::StrokeKind::Middle);
            for i in 1..3 {
                let f = i as f32 / 3.0;
                painter.vline(r.min.x + r.width() * f, r.y_range(), Line::new(1.0, Color32::from_white_alpha(90)));
                painter.hline(r.x_range(), r.min.y + r.height() * f, Line::new(1.0, Color32::from_white_alpha(90)));
            }
            let hs = handle_size(touch);
            for x in [r.min.x, r.center().x, r.max.x] {
                for y in [r.min.y, r.center().y, r.max.y] {
                    if x == r.center().x && y == r.center().y {
                        continue;
                    }
                    painter.circle(pos2(x, y), hs / 2.0, Color32::WHITE, Line::new(1.0, Color32::BLACK));
                }
            }
        }
        Interaction::Shape { from, to } => {
            // the shape kind isn't known here; the outline is drawn by draw_shape_preview
            let _ = (from, to);
        }
        Interaction::Gradient { from, to } => {
            let (a, b) = (view.to_screen(*from), view.to_screen(*to));
            painter.line_segment([a, b], dark);
            painter.line_segment([a, b], white);
            painter.circle(a, 5.0, Color32::WHITE, Line::new(1.0, Color32::BLACK));
            painter.circle(b, 5.0, Color32::BLACK, Line::new(1.0, Color32::WHITE));
        }
        _ => {}
    }
}

fn draw_cursor(app: &App, painter: &egui::Painter, hover: Pos2, ctx: &egui::Context) {
    let Some(tab) = app.tab() else { return };
    let brush = match app.tool {
        Tool::Brush => Some(&app.settings.brush),
        Tool::Eraser => Some(&app.settings.eraser),
        Tool::Clone => Some(&app.settings.clone),
        _ => None,
    };
    let size = brush.map(|b| b.size).or(match app.tool {
        Tool::Heal => Some(app.settings.heal_size),
        Tool::Retouch => Some(app.settings.retouch_size),
        _ => None,
    });
    // spot healing: show the marked area while dragging
    if let Interaction::Stroke(s) = &tab.interaction {
        if let Some(r) = s.marked().filter(|r| !r.is_empty()) {
            let a = tab.view.to_screen(vec2(r.x as f32, r.y as f32));
            let b = tab.view.to_screen(vec2((r.x + r.w) as f32, (r.y + r.h) as f32));
            painter.rect_filled(egui::Rect::from_min_max(a, b), 4.0, Color32::from_rgba_unmultiplied(255, 80, 80, 60));
        }
    }
    if let Some(size) = size {
        let r = (size * tab.view.zoom / 2.0).max(1.5);
        painter.circle_stroke(hover, r, Line::new(2.5, Color32::from_black_alpha(150)));
        painter.circle_stroke(hover, r, Line::new(1.0, Color32::WHITE));
        if app.tool == Tool::Clone {
            if let (Some(src), Some(off)) = (app.settings.clone_source, app.settings.clone_offset) {
                let p = tab.view.to_canvas(hover) + vec2(off.0 as f32, off.1 as f32);
                let s = tab.view.to_screen(p);
                painter.circle_stroke(s, r, Line::new(1.0, Color32::from_rgb(255, 200, 0)));
                let _ = src;
            } else if let Some(src) = app.settings.clone_source {
                let s = tab.view.to_screen(vec2(src.0, src.1));
                painter.line_segment([s - vec2(8.0, 0.0), s + vec2(8.0, 0.0)], Line::new(1.5, Color32::from_rgb(255, 200, 0)));
                painter.line_segment([s - vec2(0.0, 8.0), s + vec2(0.0, 8.0)], Line::new(1.5, Color32::from_rgb(255, 200, 0)));
            }
        }
        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
    } else {
        ctx.set_cursor_icon(match app.tool {
            Tool::Hand => egui::CursorIcon::Grab,
            Tool::Move => egui::CursorIcon::Move,
            Tool::Text => egui::CursorIcon::Text,
            _ => egui::CursorIcon::Crosshair,
        });
    }
}

/// Used by the self-test: drive a stroke through the same code path as the canvas.
#[allow(dead_code)]
pub fn stroke_for_test(layer: &Arc<RgbaImage>, brush: Brush, points: &[(f32, f32)]) -> (RgbaImage, Rect) {
    let mut img = (**layer).clone();
    let mut s = Stroke::begin(brush, layer, None);
    for (x, y) in points {
        s.to(&mut img, *x, *y, 1.0);
    }
    (img, s.dirty)
}

#[allow(dead_code)]
fn _unused(_: transform::Turn) {}
