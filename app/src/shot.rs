//! Scripted screenshots for checking the interface without a person at the screen.
//! `BRIGHTWORK_SHOT=out.png BRIGHTWORK_SCRIPT="touch;tool=crop;effect=curves" brightwork photo.jpg`
//! waits until the picture is open and idle, applies the script, saves a screenshot and quits.

use crate::app::App;
use crate::dialogs::Effect;
use crate::tools::Tool;
use eframe::egui;

pub struct Shot {
    path: String,
    script: Vec<String>,
    frames: u32,
    applied: bool,
    requested: bool,
    applied_at: f64,
    /// Real input played after the script, one frame's events at a time (clicks, drags, keys, typing),
    /// so menus, dialogs and the canvas get exercised the way a person would use them.
    input: std::collections::VecDeque<Vec<egui::Event>>,
}

fn nums(v: &str) -> Vec<f32> {
    v.split(',').filter_map(|n| n.trim().parse().ok()).collect()
}

fn modifiers(ctrl: bool, shift: bool) -> egui::Modifiers {
    egui::Modifiers { ctrl: ctrl && !cfg!(target_os = "macos"), mac_cmd: ctrl && cfg!(target_os = "macos"), command: ctrl, shift, alt: false }
}

fn key_named(name: &str) -> Option<egui::Key> {
    match name {
        "esc" => Some(egui::Key::Escape),
        n => egui::Key::from_name(n).or_else(|| egui::Key::from_name(&n.to_uppercase())).or_else(|| {
            let mut c = n.chars();
            c.next().and_then(|f| egui::Key::from_name(&(f.to_uppercase().collect::<String>() + c.as_str())))
        }),
    }
}

/// Input steps (positions in points, as the window's layout uses them):
/// `move=x,y` `click=x,y` `ctrlclick=x,y` `shiftclick=x,y` `rclick=x,y` `dclick=x,y` `drag=x1,y1,x2,y2`
/// `scroll=x,y,dy` `key=ctrl+shift+g` `type=words` `wait=frames`
fn input_frames(k: &str, v: &str) -> Option<Vec<Vec<egui::Event>>> {
    use egui::{Event, PointerButton, Pos2};
    // Ctrl or Shift held down through the click (egui reads held keys from ModifiersChanged)
    let held = modifiers(k == "ctrlclick", k == "shiftclick");
    let press = |p: Pos2, b: PointerButton, down: bool| Event::PointerButton { pos: p, button: b, pressed: down, modifiers: held };
    let frames = match k {
        "click" | "ctrlclick" | "shiftclick" | "rclick" | "dclick" => {
            let n = nums(v);
            let p = Pos2::new(*n.first()?, *n.get(1)?);
            let b = if k == "rclick" { PointerButton::Secondary } else { PointerButton::Primary };
            let mut f = vec![vec![Event::ModifiersChanged(held), Event::PointerMoved(p)], vec![press(p, b, true)], vec![press(p, b, false)]];
            if k == "dclick" {
                f.push(vec![press(p, b, true)]);
                f.push(vec![press(p, b, false)]);
            }
            f.extend([vec![Event::ModifiersChanged(Default::default())], vec![], vec![]]);
            f
        }
        "drag" => {
            let n = nums(v);
            let (a, b) = (Pos2::new(*n.first()?, *n.get(1)?), Pos2::new(*n.get(2)?, *n.get(3)?));
            let mut f = vec![vec![Event::PointerMoved(a)], vec![press(a, PointerButton::Primary, true)]];
            for i in 1..=12 {
                f.push(vec![Event::PointerMoved(a + (b - a) * (i as f32 / 12.0))]);
            }
            f.push(vec![press(b, PointerButton::Primary, false)]);
            f.extend([vec![], vec![], vec![]]);
            f
        }
        "key" => {
            let parts: Vec<&str> = v.split('+').collect();
            let key = key_named(parts.last()?)?;
            let m = modifiers(parts.contains(&"ctrl"), parts.contains(&"shift"));
            let ev = |down| Event::Key { key, physical_key: None, pressed: down, repeat: false, modifiers: m };
            vec![vec![ev(true)], vec![ev(false)], vec![], vec![]]
        }
        "scroll" => {
            // mouse wheel at x,y: positive dy scrolls the content up (shows what's further down)
            let n = nums(v);
            let p = Pos2::new(*n.first()?, *n.get(1)?);
            let wheel = |phase| Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -n.get(2).copied().unwrap_or(200.0)),
                phase,
                source: egui::MouseWheelSource::Wheel,
                modifiers: Default::default(),
            };
            // sent like a trackpad (start, move, end) so egui applies it at once instead of easing it in
            let mut start = wheel(egui::TouchPhase::Start);
            if let Event::MouseWheel { delta, .. } = &mut start {
                *delta = egui::Vec2::ZERO;
            }
            let mut end = start.clone();
            if let Event::MouseWheel { phase, .. } = &mut end {
                *phase = egui::TouchPhase::End;
            }
            vec![vec![Event::PointerMoved(p)], vec![start], vec![wheel(egui::TouchPhase::Move)], vec![], vec![end], vec![], vec![]]
        }
        "type" => vec![vec![Event::Text(v.replace("\\n", "\n"))], vec![], vec![]],
        "wait" => vec![vec![]; v.parse().unwrap_or(10)],
        "move" => {
            let n = nums(v);
            vec![vec![Event::PointerMoved(Pos2::new(*n.first()?, *n.get(1)?))], vec![], vec![], vec![]]
        }
        _ => return None,
    };
    Some(frames)
}

pub fn from_env() -> Option<Shot> {
    let path = std::env::var("BRIGHTWORK_SHOT").ok()?;
    let mut script = vec![];
    let mut input = std::collections::VecDeque::new();
    for step in std::env::var("BRIGHTWORK_SCRIPT").unwrap_or_default().split(';').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let (k, v) = step.split_once('=').unwrap_or((step, ""));
        match input_frames(k, v) {
            Some(f) => input.extend(f),
            None if matches!(k, "click" | "ctrlclick" | "shiftclick" | "rclick" | "dclick" | "drag" | "scroll" | "key" | "type" | "wait" | "move") => eprintln!("shot: can't read step {step:?}"),
            None => script.push(step.to_string()),
        }
    }
    Some(Shot { path, script, frames: 0, applied: false, requested: false, applied_at: 0.0, input })
}

impl App {
    /// Feed the next frame of scripted input (called from the raw input hook).
    pub fn shot_input(&mut self, raw: &mut egui::RawInput) {
        let Some(shot) = self.shot.as_mut() else { return };
        if !shot.applied || shot.frames < 8 {
            return;
        }
        if let Some(evs) = shot.input.pop_front() {
            raw.events.extend(evs);
            if shot.input.is_empty() {
                shot.frames = 0;
                shot.applied_at = raw.time.unwrap_or(shot.applied_at);
            }
        }
    }
}

impl App {
    pub fn run_shot(&mut self, ctx: &egui::Context) {
        let Some(mut shot) = self.shot.take() else { return };
        shot.frames += 1;
        ctx.request_repaint();
        let idle = self.jobs.is_empty() && self.preview_job.is_none();
        if !shot.applied && idle && shot.frames > 5 {
            shot.applied = true;
            shot.frames = 0;
            shot.applied_at = ctx.input(|i| i.time);
            for cmd in shot.script.clone() {
                let (k, v) = cmd.split_once('=').unwrap_or((cmd.as_str(), ""));
                match k {
                    "touch" => self.set_touch_mode(ctx, true, true),
                    "size" => {
                        let (w, h) = v.split_once('x').unwrap_or(("1400", "900"));
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(w.parse().unwrap_or(1400.0), h.parse().unwrap_or(900.0))));
                    }
                    "tool" => {
                        if let Some(t) = Tool::ALL.iter().find(|t| t.name().to_lowercase().starts_with(&v.to_lowercase())) {
                            self.tool = *t;
                        }
                    }
                    "select" => {
                        if let Some(t) = self.tab_mut() {
                            let (w, h) = (t.doc.width, t.doc.height);
                            t.doc.selection = Some(std::sync::Arc::new(brightwork_core::selection::ellipse(w, h, w as f32 * 0.2, h as f32 * 0.2, w as f32 * 0.7, h as f32 * 0.8)));
                        }
                    }
                    "paint" => {
                        // a brush stroke across the middle, through the same code the canvas uses
                        if let Some(t) = self.tab_mut() {
                            let (w, h) = (t.doc.width as f32, t.doc.height as f32);
                            let brush = brightwork_core::paint::Brush { size: w / 30.0, color: [230, 60, 40, 255], ..Default::default() };
                            let layer = t.doc.active_layer().pixels.clone();
                            let pts: Vec<(f32, f32)> = (0..40).map(|i| (w * (0.1 + 0.02 * i as f32), h * (0.5 + 0.15 * (i as f32 / 4.0).sin()))).collect();
                            let (img, _) = crate::canvas::stroke_for_test(&layer, brush, &pts);
                            t.doc.active_layer_mut().pixels = std::sync::Arc::new(img);
                            t.refresh();
                        }
                    }
                    "adjlayer" => {
                        use brightwork_core::adjust::*;
                        let a = match v {
                            "curves" => Adjustment::Curves(Curves { points: vec![(0.0, 0.0), (0.3, 0.2), (0.7, 0.85), (1.0, 1.0)], ..Default::default() }),
                            "bw" => Adjustment::BlackWhite(Default::default()),
                            _ => Adjustment::HueSaturation(HueSaturation { hue: 120.0, saturation: 20.0, ..Default::default() }),
                        };
                        self.add_adjustment_layer(a);
                    }
                    "masksel" => {
                        // limit the active layer to an ellipse by painting its mask black outside
                        if let Some(t) = self.tab_mut() {
                            let (w, h) = (t.doc.width, t.doc.height);
                            let m = brightwork_core::selection::ellipse(w, h, w as f32 * 0.25, h as f32 * 0.25, w as f32 * 0.75, h as f32 * 0.75);
                            t.doc.active_layer_mut().mask = Some(std::sync::Arc::new(m));
                            t.refresh();
                        }
                    }
                    "transform" => {
                        self.start_free_transform(ctx);
                        if let Some(t) = self.tab_mut() {
                            if let crate::canvas::Interaction::Transform(ft) = &mut t.interaction {
                                ft.place.sx = 0.6;
                                ft.place.sy = 0.6;
                                ft.place.angle_deg = 20.0;
                                ft.place.cx += 300.0;
                            }
                        }
                    }
                    "apply" => self.apply_free_transform(),
                    "caf" => self.content_aware_fill(ctx),
                    "sheet" => self.sheet = true,
                    "menu" => self.menu_sheet = true,
                    "combine" => {
                        let op = match v {
                            "unite" => brightwork_core::vector::BoolOp::Unite,
                            "intersect" => brightwork_core::vector::BoolOp::Intersect,
                            "exclude" => brightwork_core::vector::BoolOp::Exclude,
                            _ => brightwork_core::vector::BoolOp::Subtract,
                        };
                        self.combine_shapes(op);
                    }
                    "group" => self.edit("Group", |d| {
                        d.group_active();
                        Ok(true)
                    }),
                    "text" => {
                        let (w, h) = self.tabs.get(self.current).map_or((0.0, 0.0), |t| (t.doc.width as f32, t.doc.height as f32));
                        self.settings.text.size = h / 8.0;
                        self.text_at(egui::vec2(w * 0.12, h * 0.4), egui::vec2(w * 0.12, h * 0.4));
                        if let Some(crate::dialogs::Dialog::Text { data, .. }) = &mut self.dialog {
                            data.text = "Brightwork\nedit me".into();
                            data.style.color = [255, 255, 255, 255];
                            data.style.align = brightwork_core::text::Align::Center;
                        }
                    }
                    "pen" => {
                        // a curvy closed shape on a vector layer, selected in the Pen tool's Edit mode
                        use brightwork_core::vector::{Node, SubPath, VShape, VStroke, VectorLayer};
                        if let Some(t) = self.tabs.get_mut(self.current) {
                            let (w, h) = (t.doc.width as f32, t.doc.height as f32);
                            let nodes = vec![
                                Node::smooth((w * 0.3, h * 0.35), (w * 0.45, h * 0.2)),
                                Node::corner((w * 0.75, h * 0.3)),
                                Node::smooth((w * 0.65, h * 0.7), (w * 0.5, h * 0.8)),
                                Node::corner((w * 0.25, h * 0.65)),
                            ];
                            let mut sh = VShape::new("Blob", vec![SubPath { nodes, closed: true }]);
                            sh.fill = Some([250, 120, 40, 230]);
                            sh.stroke = Some(VStroke::new([255, 255, 255, 255], 18.0));
                            let before = t.doc.clone();
                            let (iw, ih) = (t.doc.width, t.doc.height);
                            t.doc.add_layer(brightwork_core::Layer::vector("Shape 1", VectorLayer { shapes: vec![sh] }, iw, ih));
                            t.commit("Pen path", before);
                            let id = t.doc.active_layer().id;
                            t.pen = crate::pen::PenSelection { shape: Some((id, 0)), node: Some((0, 0)) };
                        }
                        self.tool = crate::tools::Tool::Pen;
                        self.settings.pen_mode = crate::pen::PenMode::Edit;
                    }
                    "star" => {
                        use brightwork_core::shapes::{draw, ShapeKind, ShapeStyle};
                        self.edit("Shape", |d| {
                            let (w, h) = (d.width as f32, d.height as f32);
                            let mut img = image::RgbaImage::new(d.width, d.height);
                            draw(&mut img, &ShapeKind::Star { points: 5, inner: 0.45 }, (w * 0.3, h * 0.25), (w * 0.7, h * 0.7), 0.0, &ShapeStyle { fill: Some([250, 200, 40, 255]), stroke: None });
                            d.add_layer(brightwork_core::Layer::new("Star", img));
                            Ok(true)
                        });
                    }
                    "vcircle" | "vstar" => {
                        use brightwork_core::{shapes::ShapeKind, vector::{VShape, VectorLayer}};
                        let star = k == "vstar";
                        self.edit("Shape", |d| {
                            let (w, h) = (d.width as f32, d.height as f32);
                            let (kind, p0, p1, fill) = if star {
                                (ShapeKind::Star { points: 5, inner: 0.45 }, (w * 0.35, h * 0.3), (w * 0.75, h * 0.7), [250, 200, 40, 255])
                            } else {
                                (ShapeKind::Ellipse, (w * 0.15, h * 0.2), (w * 0.65, h * 0.7), [40, 90, 220, 255])
                            };
                            let shape = VShape::from_kind(&kind, p0, p1, 0.0, Some(fill), None);
                            d.add_layer(brightwork_core::Layer::vector(if star { "Star" } else { "Circle" }, VectorLayer { shapes: vec![shape] }, d.width, d.height));
                            Ok(true)
                        });
                    }
                    "style" => {
                        self.open_layer_style();
                        if let Some(crate::dialogs::Dialog::LayerStyle { entries, layer_id, .. }) = &mut self.dialog {
                            entries[0].enabled = true;
                            if let brightwork_core::effects::LayerEffect::DropShadow { distance, size, .. } = &mut entries[0].effect {
                                *distance = 40.0;
                                *size = 30.0;
                            }
                            entries[4].enabled = true;
                            if let brightwork_core::effects::LayerEffect::Stroke { width, color, .. } = &mut entries[4].effect {
                                *width = 14.0;
                                *color = [255, 255, 255, 255];
                            }
                            let fx: Vec<_> = entries.iter().filter(|e| e.enabled).cloned().collect();
                            let id = *layer_id;
                            if let Some(t) = self.tabs.get_mut(self.current) {
                                if let Some(l) = t.doc.layers.iter_mut().find(|l| l.id == id) {
                                    l.effects = fx;
                                }
                                t.refresh();
                            }
                        }
                    }
                    "deselect" => self.deselect(),
                    "smallsel" => {
                        if let Some(t) = self.tab_mut() {
                            let (w, h) = (t.doc.width as f32, t.doc.height as f32);
                            t.doc.selection = Some(std::sync::Arc::new(brightwork_core::selection::ellipse(t.doc.width, t.doc.height, w * 0.42, h * 0.42, w * 0.58, h * 0.6)));
                        }
                    }
                    "colorrange" => self.open_color_range(),
                    "ok" => {
                        match self.dialog.take() {
                            Some(crate::dialogs::Dialog::AdjustLayer { before, label, .. }) => {
                                if let Some(t) = self.tab_mut() {
                                    t.commit(label, before);
                                }
                            }
                            Some(crate::dialogs::Dialog::Text { layer_id, data, before, label }) => {
                                if let Some(t) = self.tab_mut() {
                                    if let Some(l) = t.doc.layers.iter_mut().find(|l| l.id == layer_id) {
                                        l.text = Some(data);
                                        l.render_text();
                                    }
                                    t.refresh();
                                    t.commit(label, before);
                                }
                            }
                            _ => {}
                        }
                    }
                    "layer" => self.edit("New layer", |d| {
                        d.new_empty_layer();
                        Ok(true)
                    }),
                    "effect" => {
                        use brightwork_core::{adjust::*, filter::*};
                        let e = match v {
                            "curves" => Effect::Adjust(Adjustment::Curves(Curves { points: vec![(0.0, 0.0), (0.3, 0.2), (0.7, 0.85), (1.0, 1.0)], ..Default::default() })),
                            "hue" => Effect::Adjust(Adjustment::HueSaturation(HueSaturation { hue: 40.0, saturation: 30.0, ..Default::default() })),
                            "blur" => Effect::Filter(Filter::GaussianBlur(GaussianBlur { radius: 12.0 })),
                            _ => Effect::Filter(Filter::Vignette(Vignette { amount: -60.0, ..Default::default() })),
                        };
                        self.open_effect(ctx, e);
                    }
                    "dialog" => {
                        self.dialog = Some(match v {
                            "resize" => crate::dialogs::Dialog::resize(3000, 3000),
                            "help" => crate::dialogs::Dialog::Help,
                            _ => crate::dialogs::Dialog::new_image(None),
                        })
                    }
                    "crop" => {
                        self.tool = Tool::Crop;
                        if let Some(t) = self.tab_mut() {
                            let (w, h) = (t.doc.width as f32, t.doc.height as f32);
                            t.interaction = crate::canvas::Interaction::Crop { rect: [w * 0.15, h * 0.1, w * 0.85, h * 0.75], drag: None };
                        }
                    }
                    _ => {}
                }
            }
        }
        // wait for windows to finish fading in / sizing
        if shot.applied && idle && shot.input.is_empty() && shot.frames > 20 && ctx.input(|i| i.time) - shot.applied_at > 0.8 && !shot.requested {
            shot.requested = true;
            // screenshot runs are throwaway: don't stop at "Save changes?" on the way out
            for t in &mut self.tabs {
                t.history.mark_saved();
            }
            let path = shot.path.clone();
            let c2 = ctx.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                let size = img.resolution();
                let bytes: Vec<u8> = img.pixels().iter().flat_map(|p| p.to_array()).collect();
                if let Some(buf) = image::RgbaImage::from_raw(size[0] as u32, size[1] as u32, bytes) {
                    let _ = buf.save(&path);
                }
                c2.send_viewport_cmd(egui::ViewportCommand::Close);
            })));
        }
        self.shot = Some(shot);
    }
}
