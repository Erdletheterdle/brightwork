//! The Pen tool: draw and edit vector paths on vector layers.
//!
//! Draw: tap to place a corner point, press and drag to pull out a smooth curve, tap the first
//! point to close the shape; "Done" (or Enter) leaves it open. Edit: tap a shape to select it and
//! drag to move it; drag its points and curve handles; double-tap an outline to add a point,
//! double-tap a point to switch it between corner and smooth.

use crate::app::{App, Tab};
use crate::canvas::{Interaction, View};
use brightwork_core::vector::{self, Node, NodeHit, NodePart, SubPath, VShape, VStroke, VectorLayer};
use brightwork_core::{Document, Layer};
use eframe::egui::{self, Color32, Pos2, RichText, Vec2, vec2};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PenMode {
    #[default]
    Draw,
    Edit,
}

#[derive(Clone, Debug)]
enum Drag {
    /// Pulling the handles out of a node just placed.
    NewNode { node: usize, press: Vec2 },
    /// Moving a point or one of its handles.
    Node { hit: NodeHit, last: Vec2 },
    /// Moving the whole shape.
    Shape { last: Vec2 },
}

/// A path being drawn or edited.
pub struct PenWork {
    layer_id: u64,
    shape: usize,
    /// Still adding points (Draw mode).
    drawing: bool,
    drag: Option<Drag>,
    /// The document before this edit, for undo.
    before: Document,
    changed: bool,
    last_render: f64,
}

/// Which shape is selected for editing (layer id, shape index) and which point.
#[derive(Clone, Copy, Debug, Default)]
pub struct PenSelection {
    pub shape: Option<(u64, usize)>,
    pub node: Option<(usize, usize)>,
}

fn layer_index(doc: &Document, id: u64) -> Option<usize> {
    doc.layers.iter().position(|l| l.id == id)
}

fn shape_mut(tab: &mut Tab, id: u64, shape: usize) -> Option<&mut VShape> {
    let i = layer_index(&tab.doc, id)?;
    tab.doc.layers[i].vector.as_mut()?.shapes.get_mut(shape)
}

fn shape_ref(tab: &Tab, id: u64, shape: usize) -> Option<&VShape> {
    let i = layer_index(&tab.doc, id)?;
    tab.doc.layers[i].vector.as_ref()?.shapes.get(shape)
}

/// Redraw a vector layer's pixels from its shapes.
pub fn rerender(tab: &mut Tab, id: u64) {
    if let Some(i) = layer_index(&tab.doc, id) {
        tab.doc.layers[i].render_vector();
        tab.display.invalidate_all();
    }
}

fn style(app: &App) -> (Option<[u8; 4]>, Option<VStroke>) {
    let s = &app.settings;
    let fill = s.shape_fill.then_some(app.primary);
    let stroke = (s.shape_stroke || !s.shape_fill).then(|| VStroke {
        color: if s.shape_fill { app.secondary } else { app.primary },
        width: s.shape_stroke_width,
        cap: vector::LineCap::Round,
        join: vector::LineJoin::Round,
    });
    (fill, stroke)
}

fn screen_tol(tab: &Tab, px: f32) -> f32 {
    px / tab.view.zoom
}

fn v(p: (f32, f32)) -> Vec2 {
    vec2(p.0, p.1)
}

fn t(p: Vec2) -> (f32, f32) {
    (p.x, p.y)
}

/// The tool changed or something else took over: keep what was drawn (with undo) or drop a lone point.
pub fn cancel(tab: &mut Tab, work: Box<PenWork>) {
    let work = *work;
    // a pinch starts with one finger: that finger's point was placed by accident, so take it back
    if work.drawing {
        if let Some(Drag::NewNode { node, .. }) = work.drag {
            if let Some(shape) = shape_mut(tab, work.layer_id, work.shape) {
                if let Some(path) = shape.paths.last_mut() {
                    if node + 1 == path.nodes.len() && node > 0 {
                        path.nodes.pop();
                    }
                }
            }
        }
    }
    let keep = shape_ref(tab, work.layer_id, work.shape).is_some_and(|s| s.paths.iter().any(|p| p.nodes.len() >= 2));
    if work.drawing && !keep {
        tab.doc = work.before;
        tab.refresh();
        return;
    }
    rerender(tab, work.layer_id);
    if work.changed {
        tab.commit(if work.drawing { "Pen path" } else { "Edit path" }, work.before);
    }
}

/// Finish the path being drawn: keep it if it has at least two points, then record undo.
pub fn finish(app: &mut App) {
    let Some(tab) = app.tab_mut() else { return };
    let Interaction::Pen(work) = std::mem::replace(&mut tab.interaction, Interaction::None) else { return };
    let work = *work;
    let keep = shape_ref(tab, work.layer_id, work.shape).is_some_and(|s| s.paths.iter().any(|p| p.nodes.len() >= 2));
    if !keep {
        // a lone point: drop it (and the layer, if we made it for this path and it's now empty)
        if let Some(i) = layer_index(&tab.doc, work.layer_id) {
            if let Some(vl) = tab.doc.layers[i].vector.as_mut() {
                if work.shape < vl.shapes.len() {
                    vl.shapes.remove(work.shape);
                }
            }
        }
        tab.doc = work.before;
        tab.refresh();
        return;
    }
    rerender(tab, work.layer_id);
    if work.changed || work.drawing {
        let label = if work.drawing { "Pen path" } else { "Edit path" };
        tab.commit(label, work.before);
    }
    tab.pen.shape = Some((work.layer_id, work.shape));
}

/// `p` is the (possibly snapped) pointer for placing and dragging; `raw` is where it really is,
/// for finding points and shapes under it.
pub fn input(app: &mut App, ctx: &egui::Context, response: &egui::Response, p: Vec2, raw: Vec2) {
    let mode = app.settings.pen_mode;
    let (pressed, released, down) = ctx.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_released(), i.pointer.primary_down()));
    let press_here = pressed && response.contains_pointer();
    let now = ctx.input(|i| i.time);
    if ctx.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Escape)) {
        finish(app);
        return;
    }
    match mode {
        PenMode::Draw => draw_input(app, response, p, press_here, released, down, now),
        PenMode::Edit => edit_input(app, response, p, raw, press_here, released, down, now),
    }
}

fn draw_input(app: &mut App, _response: &egui::Response, p: Vec2, press: bool, released: bool, down: bool, now: f64) {
    let (fill, stroke) = style(app);
    let idx = app.current;
    if press {
        let drawing = matches!(&app.tabs[idx].interaction, Interaction::Pen(w) if w.drawing);
        if !drawing {
            // new path: on the active vector layer, or a new vector layer above the active one
            if app.layer_locked() {
                return;
            }
            let tab = &mut app.tabs[idx];
            crate::canvas::cancel_interaction(tab);
            let before = tab.doc.clone();
            let (w, h) = (tab.doc.width, tab.doc.height);
            if tab.doc.active_layer().vector.is_none() {
                let n = tab.doc.layers.iter().filter(|l| l.vector.is_some()).count() + 1;
                tab.doc.add_layer(Layer::vector(format!("Shape {n}"), VectorLayer::default(), w, h));
            }
            let layer = tab.doc.active_layer_mut();
            let layer_id = layer.id;
            let vl = layer.vector.as_mut().expect("vector layer");
            vl.shapes.push(VShape {
                name: format!("Path {}", vl.shapes.len() + 1),
                paths: vec![SubPath { nodes: vec![Node::corner(t(p))], closed: false }],
                fill,
                fill_rule: vector::FillRule::NonZero,
                stroke,
                opacity: 1.0,
                visible: true,
            });
            let shape = vl.shapes.len() - 1;
            tab.pen = PenSelection { shape: Some((layer_id, shape)), node: Some((0, 0)) };
            tab.interaction = Interaction::Pen(Box::new(PenWork { layer_id, shape, drawing: true, drag: Some(Drag::NewNode { node: 0, press: p }), before, changed: true, last_render: 0.0 }));
            return;
        }
        let tab = &mut app.tabs[idx];
        let tol = screen_tol(tab, 16.0);
        let Interaction::Pen(work) = &mut tab.interaction else { return };
        let (id, si) = (work.layer_id, work.shape);
        let Some(i) = layer_index(&tab.doc, id) else { return };
        let Some(shape) = tab.doc.layers[i].vector.as_mut().and_then(|vl| vl.shapes.get_mut(si)) else { return };
        let path = shape.paths.last_mut().expect("a path");
        let first = v(path.nodes[0].pos);
        if path.nodes.len() >= 2 && (p - first).length() <= tol {
            // tapped the first point: close the shape and finish
            path.closed = true;
            work.drag = None;
            finish(app);
            return;
        }
        path.nodes.push(Node::corner(t(p)));
        let node = path.nodes.len() - 1;
        tab.pen.node = Some((shape.paths.len() - 1, node));
        work.drag = Some(Drag::NewNode { node, press: p });
        rerender_throttled(tab, now, true);
        return;
    }
    let tab = &mut app.tabs[idx];
    let Interaction::Pen(work) = &mut tab.interaction else { return };
    if down {
        if let Some(Drag::NewNode { node, press }) = work.drag.clone() {
            let (id, si) = (work.layer_id, work.shape);
            let zoom = tab.view.zoom;
            if let Some(shape) = shape_mut(tab, id, si) {
                let path = shape.paths.last_mut().expect("a path");
                if (p - press).length() * zoom > 4.0 {
                    // dragging out a curve: the handles mirror each other
                    let pos = path.nodes[node].pos;
                    path.nodes[node] = Node::smooth(pos, t(p));
                } else {
                    path.nodes[node] = Node::corner(path.nodes[node].pos);
                }
            }
            rerender_throttled(tab, now, false);
        }
    }
    if released {
        if let Interaction::Pen(work) = &mut tab.interaction {
            work.drag = None;
        }
        rerender_throttled(tab, now, true);
    }
}

#[allow(clippy::too_many_arguments)]
fn edit_input(app: &mut App, response: &egui::Response, p: Vec2, raw: Vec2, press: bool, released: bool, down: bool, now: f64) {
    let idx = app.current;
    let tab = &mut app.tabs[idx];
    let tol = screen_tol(tab, 14.0);

    if response.double_clicked() {
        if let Some((id, si)) = tab.pen.shape {
            let before = tab.doc.clone();
            let mut did = None;
            if let Some(shape) = shape_mut(tab, id, si) {
                if let Some(hit) = vector::hit_node(shape, t(raw), tol) {
                    // corner <-> smooth
                    let n = &mut shape.paths[hit.path].nodes[hit.node];
                    *n = if n.is_corner() {
                        let len = (tol * 3.0).max(20.0);
                        Node { pos: n.pos, handle_in: (n.pos.0 - len, n.pos.1), handle_out: (n.pos.0 + len, n.pos.1) }
                    } else {
                        Node::corner(n.pos)
                    };
                    did = Some(("Change point", Some((hit.path, hit.node))));
                } else if let Some((path, seg, tt)) = vector::nearest_segment(shape, t(raw), tol) {
                    vector::insert_node(shape, path, seg, tt);
                    did = Some(("Add point", Some((path, seg + 1))));
                }
            }
            if let Some((label, node)) = did {
                tab.interaction = Interaction::None;
                rerender(tab, id);
                tab.commit(label, before);
                tab.pen.node = node;
                return;
            }
        }
    }

    if press {
        crate::canvas::cancel_interaction(tab);
        let before = tab.doc.clone();
        // 1. a point or handle of the selected shape
        if let Some((id, si)) = tab.pen.shape {
            if let Some(hit) = shape_ref(tab, id, si).and_then(|s| vector::hit_node(s, t(raw), tol)) {
                tab.pen.node = Some((hit.path, hit.node));
                tab.interaction = Interaction::Pen(Box::new(PenWork { layer_id: id, shape: si, drawing: false, drag: Some(Drag::Node { hit, last: p }), before, changed: false, last_render: 0.0 }));
                return;
            }
        }
        // 2. a shape: the active layer first, then any vector layer from the top
        let active = tab.doc.active;
        let order: Vec<usize> = std::iter::once(active).chain((0..tab.doc.layers.len()).rev().filter(|&i| i != active)).collect();
        for i in order {
            let l = &tab.doc.layers[i];
            if !tab.doc.effective(i).0 || tab.doc.locked_at(i) {
                continue;
            }
            let Some(vl) = &l.vector else { continue };
            if let Some(si) = vector::hit_shape(vl, t(raw), tol) {
                let id = l.id;
                tab.doc.active = i;
                tab.pen = PenSelection { shape: Some((id, si)), node: None };
                tab.interaction = Interaction::Pen(Box::new(PenWork { layer_id: id, shape: si, drawing: false, drag: Some(Drag::Shape { last: p }), before, changed: false, last_render: 0.0 }));
                return;
            }
        }
        tab.pen = PenSelection::default();
        return;
    }

    let zoom = tab.view.zoom;
    let Interaction::Pen(work) = &mut tab.interaction else { return };
    if down {
        let (id, si) = (work.layer_id, work.shape);
        match work.drag.clone() {
            Some(Drag::Node { hit, last }) => {
                let d = p - last;
                if d.length() * zoom < 0.5 {
                    return;
                }
                work.drag = Some(Drag::Node { hit, last: p });
                work.changed = true;
                if let Some(shape) = shape_mut(tab, id, si) {
                    let n = &mut shape.paths[hit.path].nodes[hit.node];
                    let add = |q: (f32, f32)| (q.0 + d.x, q.1 + d.y);
                    match hit.part {
                        NodePart::Anchor => {
                            n.pos = add(n.pos);
                            n.handle_in = add(n.handle_in);
                            n.handle_out = add(n.handle_out);
                        }
                        NodePart::HandleOut | NodePart::HandleIn => {
                            let pos = v(n.pos);
                            let (moved, other) = if hit.part == NodePart::HandleOut { (&mut n.handle_out, &mut n.handle_in) } else { (&mut n.handle_in, &mut n.handle_out) };
                            let was_smooth = {
                                let (a, b) = (v(*moved) - pos, v(*other) - pos);
                                a.length() > 0.01 && b.length() > 0.01 && (a.normalized().dot(b.normalized()) + 1.0).abs() < 0.02
                            };
                            *moved = t(p);
                            if was_smooth {
                                // keep the curve smooth through the point: turn the other handle with it
                                let len = (v(*other) - pos).length();
                                let dir = (pos - p).normalized();
                                if dir.is_finite() {
                                    *other = t(pos + dir * len);
                                }
                            }
                        }
                    }
                }
                rerender_throttled(tab, now, false);
            }
            Some(Drag::Shape { last }) => {
                let d = p - last;
                if d.length() * zoom < 0.5 {
                    return;
                }
                work.drag = Some(Drag::Shape { last: p });
                work.changed = true;
                if let Some(shape) = shape_mut(tab, id, si) {
                    shape.transform(|q| (q.0 + d.x, q.1 + d.y));
                }
                rerender_throttled(tab, now, false);
            }
            _ => {}
        }
    }
    if released {
        let Interaction::Pen(work) = std::mem::replace(&mut tab.interaction, Interaction::None) else { return };
        let work = *work;
        rerender(tab, work.layer_id);
        if work.changed {
            let label = if matches!(work.drag, Some(Drag::Shape { .. })) { "Move shape" } else { "Edit path" };
            tab.commit(label, work.before);
        }
    }
}

/// Re-render the layer being edited, at most ~20 times a second while dragging (always when `force`).
fn rerender_throttled(tab: &mut Tab, now: f64, force: bool) {
    let Interaction::Pen(work) = &mut tab.interaction else { return };
    if !force && now - work.last_render < 0.05 {
        return;
    }
    work.last_render = now;
    let id = work.layer_id;
    rerender(tab, id);
}

/// The path outline, its points and handles, over the canvas.
pub fn draw_overlay(tab: &Tab, painter: &egui::Painter, view: &View, hover: Option<Pos2>) {
    let Some((id, si)) = tab.pen.shape else { return };
    let Some(shape) = shape_ref(tab, id, si) else { return };
    let blue = Color32::from_rgb(40, 150, 255);
    let line = egui::Stroke::new(1.5, blue);
    let sc = |p: (f32, f32)| view.to_screen(v(p));
    for (pi, path) in shape.paths.iter().enumerate() {
        let n = path.nodes.len();
        let segs = if path.closed { n } else { n.saturating_sub(1) };
        for i in 0..segs {
            let (a, b) = (&path.nodes[i], &path.nodes[(i + 1) % n]);
            let pts = [sc(a.pos), sc(a.handle_out), sc(b.handle_in), sc(b.pos)];
            painter.add(egui::epaint::CubicBezierShape::from_points_stroke(pts, false, Color32::TRANSPARENT, line));
        }
        // rubber band from the last point to the pointer while drawing
        let drawing = matches!(&tab.interaction, Interaction::Pen(w) if w.drawing && w.drag.is_none());
        if drawing && pi == shape.paths.len() - 1 && !path.closed {
            if let (Some(h), Some(last)) = (hover, path.nodes.last()) {
                painter.line_segment([sc(last.pos), h], egui::Stroke::new(1.0, blue.gamma_multiply(0.6)));
            }
        }
        for (ni, node) in path.nodes.iter().enumerate() {
            let selected = tab.pen.node == Some((pi, ni));
            let p = sc(node.pos);
            if selected || drawing {
                for h in [node.handle_in, node.handle_out] {
                    let hp = sc(h);
                    if (hp - p).length() > 1.0 {
                        painter.line_segment([p, hp], egui::Stroke::new(1.0, blue));
                        painter.circle(hp, 5.0, Color32::WHITE, egui::Stroke::new(1.5, blue));
                    }
                }
            }
            let r = egui::Rect::from_center_size(p, vec2(10.0, 10.0));
            painter.rect(r, 1.0, if selected { blue } else { Color32::WHITE }, egui::Stroke::new(1.5, blue), egui::StrokeKind::Middle);
        }
    }
}

/// The Pen tool's settings row.
pub fn options(app: &mut App, ui: &mut egui::Ui) {
    let drawing = app.tab().is_some_and(|t| matches!(&t.interaction, Interaction::Pen(w) if w.drawing));
    ui.selectable_value(&mut app.settings.pen_mode, PenMode::Draw, "Draw");
    ui.selectable_value(&mut app.settings.pen_mode, PenMode::Edit, "Edit");
    if drawing && ui.button(RichText::new("Done").strong()).clicked() {
        finish(app);
    }
    ui.separator();
    let s = &mut app.settings;
    ui.checkbox(&mut s.shape_fill, "Fill");
    ui.checkbox(&mut s.shape_stroke, "Outline");
    ui.label("Width");
    ui.add(egui::Slider::new(&mut s.shape_stroke_width, 0.5..=200.0).logarithmic(true).suffix(" px"));

    // the selected shape
    let Some(tab) = app.tabs.get(app.current) else { return };
    let Some((id, si)) = tab.pen.shape else {
        if app.settings.pen_mode == PenMode::Edit {
            ui.label(RichText::new("Tap a shape to edit it.").weak());
        }
        return;
    };
    if shape_ref(tab, id, si).is_none() {
        return;
    }
    ui.separator();
    let node = tab.pen.node;
    let (primary, secondary, fill_on, stroke_on, width) = (app.primary, app.secondary, app.settings.shape_fill, app.settings.shape_stroke, app.settings.shape_stroke_width);
    let mut act: Option<(&str, Box<dyn FnOnce(&mut VShape) -> bool>)> = None;
    if ui.button("Apply colours").on_hover_text("Give the selected shape the current fill/outline settings and colours").clicked() {
        act = Some((
            "Shape colours",
            Box::new(move |s: &mut VShape| {
                s.fill = fill_on.then_some(primary);
                s.stroke = (stroke_on || !fill_on).then(|| {
                    let mut st = s.stroke.clone().unwrap_or(VStroke { color: secondary, width, cap: vector::LineCap::Round, join: vector::LineJoin::Round });
                    st.color = if fill_on { secondary } else { primary };
                    st.width = width;
                    st
                });
                true
            }),
        ));
    }
    if let Some((pi, ni)) = node {
        if ui.button("Corner / smooth").clicked() {
            act = Some((
                "Change point",
                Box::new(move |s: &mut VShape| {
                    let Some(n) = s.paths.get_mut(pi).and_then(|p| p.nodes.get_mut(ni)) else { return false };
                    *n = if n.is_corner() { Node { pos: n.pos, handle_in: (n.pos.0 - 30.0, n.pos.1), handle_out: (n.pos.0 + 30.0, n.pos.1) } } else { Node::corner(n.pos) };
                    true
                }),
            ));
        }
        if ui.button("Delete point").clicked() {
            act = Some(("Delete point", Box::new(move |s: &mut VShape| vector::delete_node(s, pi, ni))));
        }
    }
    let delete_shape = ui.button("Delete shape").clicked();
    if let Some((label, f)) = act {
        let tab = &mut app.tabs[app.current];
        let before = tab.doc.clone();
        let changed = shape_mut(tab, id, si).map(f).unwrap_or(false);
        if changed {
            rerender(tab, id);
            tab.commit(label, before);
            if label == "Delete point" {
                tab.pen.node = None;
            }
        }
    }
    if delete_shape {
        let tab = &mut app.tabs[app.current];
        let before = tab.doc.clone();
        if let Some(i) = layer_index(&tab.doc, id) {
            if let Some(vl) = tab.doc.layers[i].vector.as_mut() {
                if si < vl.shapes.len() {
                    vl.shapes.remove(si);
                }
            }
            rerender(tab, id);
            tab.commit("Delete shape", before);
            tab.pen = PenSelection::default();
        }
    }
}
