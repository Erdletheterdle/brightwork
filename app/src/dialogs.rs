//! Dialogs: new picture, resize, canvas size, rotate, adjustments and filters (with live preview),
//! text, export quality, crash recovery, unsaved-changes prompts, help and about.

use crate::app::App;
use brightwork_core::adjust::{self, Adjustment, Channel};
use brightwork_core::filter::{self, Filter};
use brightwork_core::text::{self, Align};
use brightwork_core::transform::{self, Anchor, Resample};
use brightwork_core::{selection, Document, Layer};
use eframe::egui::{self, vec2, Color32, RichText, Sense};
use image::{GrayImage, RgbaImage};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Adjust(Adjustment),
    Filter(Filter),
}

impl Effect {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        match self {
            Effect::Adjust(a) => a.apply(img, mask),
            Effect::Filter(f) => f.apply(img, mask),
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Effect::Adjust(a) => a.name(),
            Effect::Filter(f) => f.name(),
        }
    }
    /// Effects with nothing to set are applied straight away.
    fn has_settings(&self) -> bool {
        !matches!(self, Effect::Adjust(Adjustment::Invert | Adjustment::Desaturate) | Effect::Filter(Filter::EdgeDetect))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Background {
    White,
    Black,
    Transparent,
    Primary,
}

pub enum Dialog {
    NewImage { w: u32, h: u32, bg: Background },
    Resize { w: u32, h: u32, orig: (u32, u32), keep: bool, how: Resample },
    Canvas { w: u32, h: u32, orig: (u32, u32), anchor: Anchor },
    Rotate { degrees: f32, expand: bool },
    Feather(f32),
    Grow(i32),
    Effect { effect: Effect, sent: Option<Effect>, preview: bool },
    /// Layer styles of one layer: one entry per kind, edited live.
    LayerStyle { layer_id: u64, entries: Vec<brightwork_core::effects::EffectEntry>, before: Document, open: usize },
    /// Select by colour: the composite is kept so changes are quick.
    ColorRange { color: [u8; 3], fuzz: f32, image: Arc<RgbaImage>, before: Document, shown: Option<([u8; 3], f32)> },
    /// Editing an adjustment layer's settings: changes show live; Cancel puts `before` back.
    AdjustLayer { layer_id: u64, effect: Effect, before: Document, label: &'static str },
    /// Editing a text layer live: its settings, and the document before (OK records undo, Cancel restores).
    Text { layer_id: u64, data: brightwork_core::text::TextLayer, before: Document, label: &'static str },
    RenameLayer(String),
    JpegQuality(PathBuf),
    Recover(Vec<(String, PathBuf)>),
    Help,
    About,
    /// In-app file browser (Android has no file dialog we can call): folder, and its listing once read.
    Browse { dir: PathBuf, entries: Option<Result<Vec<(String, PathBuf, bool)>, String>> },
    /// Android export: pick a format; the file goes to Pictures/Brightwork.
    ExportFormat(String),
}

impl Dialog {
    pub fn new_image(like: Option<(u32, u32)>) -> Self {
        let (w, h) = like.unwrap_or((1920, 1080));
        Dialog::NewImage { w, h, bg: Background::White }
    }
    pub fn resize(w: u32, h: u32) -> Self {
        Dialog::Resize { w, h, orig: (w, h), keep: true, how: Resample::Lanczos }
    }
    pub fn canvas(w: u32, h: u32) -> Self {
        Dialog::Canvas { w, h, orig: (w, h), anchor: Anchor::default() }
    }
    pub fn browse(dir: PathBuf) -> Self {
        Dialog::Browse { dir, entries: None }
    }

    pub fn is_effect(&self) -> bool {
        matches!(self, Dialog::Effect { .. })
    }
    /// Dialogs that make no sense once the picture they were for is closed.
    pub fn needs_document(&self) -> bool {
        !matches!(self, Dialog::NewImage { .. } | Dialog::Recover(_) | Dialog::Help | Dialog::About | Dialog::Browse { .. })
    }
}

impl App {
    /// Text tool tap: edit the text layer under the finger, or start new text there.
    pub fn text_at(&mut self, hit: eframe::egui::Vec2, place: eframe::egui::Vec2) {
        let (x, y) = (hit.x, hit.y);
        let Some(t) = self.tabs.get_mut(self.current) else { return };
        let hit = (0..t.doc.layers.len()).rev().find(|&i| {
            let l = &t.doc.layers[i];
            t.doc.effective(i).0 && !t.doc.locked_at(i) && l.text.as_ref().is_some_and(|tx| {
                let (bx, by, bw, bh) = tx.bounds();
                x >= bx - 8.0 && x <= bx + bw + 8.0 && y >= by - 8.0 && y <= by + bh + 8.0
            })
        });
        let before = t.doc.clone();
        if let Some(i) = hit {
            t.doc.active = i;
            let data = t.doc.layers[i].text.clone().expect("text layer");
            let layer_id = t.doc.layers[i].id;
            self.dialog = Some(Dialog::Text { layer_id, data, before, label: "Edit text" });
            return;
        }
        // new text is a new layer of its own, so a locked or pixel-less active layer doesn't matter
        let mut style = self.settings.text.clone();
        style.color = self.primary;
        if !self.text_sized {
            // readable on this picture: about a fifteenth of its shorter side
            let t = &self.tabs[self.current];
            style.size = (t.doc.width.min(t.doc.height) as f32 / 15.0).round().clamp(12.0, 1000.0);
        }
        let (font, font_name) = match &self.settings.font {
            Some((n, p)) => (Some(p.clone()), n.clone()),
            None => (None, "Built-in (Ubuntu Light)".to_string()),
        };
        let data = brightwork_core::text::TextLayer { text: String::new(), font, font_name, style, x: place.x, y: place.y };
        let t = &mut self.tabs[self.current];
        let (w, h) = (t.doc.width, t.doc.height);
        t.doc.add_layer(Layer::text("Text", data.clone(), w, h));
        let layer_id = t.doc.active_layer().id;
        t.refresh();
        self.dialog = Some(Dialog::Text { layer_id, data, before, label: "Text" });
    }

    /// Edit the active text layer (Layer menu).
    pub fn edit_text_layer(&mut self) {
        let Some(t) = self.tab() else { return };
        let Some(tx) = &t.doc.active_layer().text else { return };
        let at = eframe::egui::vec2(tx.x + 1.0, tx.y + 1.0);
        self.text_at(at, at);
    }

    /// The picked layers (groups: with everything inside) can't be moved or turned as a whole. Says why.
    pub fn block_locked(&mut self) -> bool {
        let locked = self.tab().is_some_and(|t| t.doc.picks().into_iter().any(|i| t.doc.block_locked(i)));
        if locked {
            self.error("A locked layer can't move. Unlock it in the Layers panel.");
        }
        locked
    }

    /// Line the active layer or group up with the canvas or selection.
    pub fn align(&mut self, to: brightwork_core::transform::AlignTo) {
        if self.block_locked() {
            return;
        }
        self.edit(to.name(), |d| Ok(brightwork_core::transform::align_layer(d, to)));
    }

    /// Space out the layers in the active group.
    pub fn distribute(&mut self, across: bool) {
        // the whole group moves layers around, so any lock in it refuses
        let group_locked = self.tab().is_some_and(|t| {
            let picks = t.doc.picks();
            if picks.len() > 1 {
                return picks.into_iter().any(|i| t.doc.block_locked(i));
            }
            let a = t.doc.active;
            let g = if t.doc.layers[a].is_group { Some(a) } else { t.doc.layers[a].parent.and_then(|id| t.doc.layers.iter().position(|l| l.id == id)) };
            g.is_some_and(|g| t.doc.block_locked(g))
        });
        if group_locked {
            self.error("One of these layers is locked. Unlock it in the Layers panel to space them out.");
            return;
        }
        self.edit("Space out", |d| brightwork_core::transform::distribute(d, across));
    }

    /// Unite / subtract / intersect / exclude shapes (Layer menu).
    pub fn combine_shapes(&mut self, op: brightwork_core::vector::BoolOp) {
        let Some(t) = self.tab_mut() else { return };
        let before = t.doc.clone();
        match t.doc.combine_shapes(op) {
            Ok(_) => {
                t.refresh();
                t.commit(op.name(), before);
            }
            Err(e) => {
                t.doc = before;
                self.error(e);
            }
        }
    }

    /// Turn the active text layer into vector shapes (reshape the letters with the Pen tool).
    pub fn text_to_shapes(&mut self) {
        self.edit("Text to shapes", |d| {
            Ok(d.active_layer_mut().text_to_shapes())
        });
    }

    pub fn open_layer_style(&mut self) {
        use brightwork_core::effects::{EffectEntry, LayerEffect};
        let Some(t) = self.tab() else { return };
        let l = t.doc.active_layer();
        if l.is_adjustment() {
            self.error("Adjustment layers can't have styles. Pick a normal layer.");
            return;
        }
        let entries = LayerEffect::all_defaults()
            .into_iter()
            .map(|d| {
                l.effects.iter().find(|e| std::mem::discriminant(&e.effect) == std::mem::discriminant(&d)).cloned().unwrap_or(EffectEntry { effect: d, enabled: false })
            })
            .collect();
        self.dialog = Some(Dialog::LayerStyle { layer_id: l.id, entries, before: t.doc.clone(), open: 0 });
    }

    pub fn open_color_range(&mut self) {
        let Some(t) = self.tab() else { return };
        let image = Arc::new(t.doc.composite());
        let c = self.primary;
        self.dialog = Some(Dialog::ColorRange { color: [c[0], c[1], c[2]], fuzz: 40.0, image, before: t.doc.clone(), shown: None });
    }

    pub fn content_aware_fill(&mut self, ctx: &egui::Context) {
        if self.layer_locked() {
            return;
        }
        if self.tab().is_some_and(|t| t.doc.selection.is_none()) {
            self.error("Select what to remove first (a lasso around it works well), then choose Content-aware fill.");
            return;
        }
        self.edit_in_background(ctx, "Content-aware fill", |d| {
            let sel = d.selection.clone().ok_or("Nothing is selected.")?;
            let layer = d.active_layer_mut();
            let r = brightwork_core::retouch::content_aware_fill(layer.pixels_mut(), &sel);
            if r.is_empty() { Err("Nothing was filled: the selection is empty.".into()) } else { Ok(()) }
        });
    }

    /// Add an adjustment layer above the active layer (masked to the selection, if any) and open its settings.
    pub fn add_adjustment_layer(&mut self, adj: Adjustment) {
        let Some(t) = self.tab_mut() else { return };
        let before = t.doc.clone();
        let name = Effect::Adjust(adj.clone()).name().to_string();
        let mut l = Layer::adjustment(name, adj.clone());
        l.mask = Some(t.doc.selection.clone().unwrap_or_else(|| Arc::new(selection::all(t.doc.width, t.doc.height))));
        let layer_id = l.id;
        t.doc.add_layer(l);
        t.doc.selection = None;
        t.refresh();
        let has_settings = Effect::Adjust(adj.clone()).has_settings();
        if has_settings {
            self.dialog = Some(Dialog::AdjustLayer { layer_id, effect: Effect::Adjust(adj), before, label: "New adjustment layer" });
        } else if let Some(t) = self.tab_mut() {
            t.commit("New adjustment layer", before);
        }
    }

    /// Re-open the settings of the active adjustment layer.
    pub fn edit_adjustment_layer(&mut self) {
        let Some(t) = self.tab() else { return };
        let l = t.doc.active_layer();
        if let Some(a) = &l.adjustment {
            if Effect::Adjust(a.clone()).has_settings() {
                self.dialog = Some(Dialog::AdjustLayer { layer_id: l.id, effect: Effect::Adjust(a.clone()), before: t.doc.clone(), label: "Edit adjustment layer" });
            }
        }
    }

    pub fn open_effect(&mut self, ctx: &egui::Context, effect: Effect) {
        if self.layer_locked() {
            return;
        }
        if !effect.has_settings() {
            self.apply_effect(ctx, effect);
            return;
        }
        self.cancel_preview();
        self.dialog = Some(Dialog::Effect { effect, sent: None, preview: true });
    }
}

fn adjustment_items() -> Vec<(&'static str, Adjustment)> {
    use adjust::*;
    vec![
        ("Brightness and contrast…", Adjustment::BrightnessContrast(BrightnessContrast::default())),
        ("Exposure…", Adjustment::Exposure(Exposure::default())),
        ("Levels…", Adjustment::Levels(Levels::default())),
        ("Curves…", Adjustment::Curves(Curves::default())),
        ("Hue and saturation…", Adjustment::HueSaturation(HueSaturation::default())),
        ("Vibrance…", Adjustment::Vibrance(Vibrance::default())),
        ("White balance…", Adjustment::WhiteBalance(WhiteBalance::default())),
        ("Colour balance…", Adjustment::ColorBalance(ColorBalance::default())),
        ("Shadows and highlights…", Adjustment::ShadowsHighlights(ShadowsHighlights::default())),
        ("Black and white…", Adjustment::BlackWhite(BlackWhite::default())),
        ("Channel mixer…", Adjustment::ChannelMixer(ChannelMixer::default())),
        ("Sepia…", Adjustment::Sepia(Sepia::default())),
        ("Photo filter…", Adjustment::PhotoFilter(PhotoFilter::default())),
        ("Gradient map…", Adjustment::GradientMap(GradientMap::default())),
        ("Threshold…", Adjustment::Threshold(Threshold::default())),
        ("Posterize…", Adjustment::Posterize(Posterize::default())),
        ("Desaturate", Adjustment::Desaturate),
        ("Invert", Adjustment::Invert),
    ]
}

/// Adjustments that can be adjustment layers.
pub fn adjustment_layer_menu(ui: &mut egui::Ui) -> Option<Adjustment> {
    let mut out = None;
    for (label, a) in adjustment_items() {
        if brightwork_core::document::can_be_layer(&a) && ui.button(label.trim_end_matches('…')).clicked() {
            out = Some(a);
        }
    }
    out
}

pub fn adjustment_menu(ui: &mut egui::Ui) -> Option<Effect> {
    let items = adjustment_items();
    let mut out = None;
    for (label, a) in items {
        if ui.button(label).clicked() {
            out = Some(Effect::Adjust(a));
        }
        if label.starts_with("Shadows") || label.starts_with("Channel") {
            ui.separator();
        }
    }
    ui.separator();
    if ui.button("Auto levels").clicked() {
        ui.ctx().data_mut(|d| d.insert_temp(egui::Id::unique("auto-levels"), true));
    }
    out
}

pub fn filter_menu(ui: &mut egui::Ui) -> Option<Effect> {
    use filter::*;
    let mut out = None;
    let mut item = |ui: &mut egui::Ui, label: &str, f: Filter| {
        if ui.button(label).clicked() {
            out = Some(Effect::Filter(f));
        }
    };
    crate::panels::submenu(ui, "Blur", |ui| {
        item(ui, "Gaussian blur…", Filter::GaussianBlur(GaussianBlur::default()));
        item(ui, "Box blur…", Filter::BoxBlur(BoxBlur::default()));
        item(ui, "Motion blur…", Filter::MotionBlur(MotionBlur::default()));
        item(ui, "Zoom blur…", Filter::RadialZoomBlur(RadialZoomBlur::default()));
    });
    crate::panels::submenu(ui, "Sharpen", |ui| {
        item(ui, "Unsharp mask…", Filter::UnsharpMask(UnsharpMask::default()));
        item(ui, "Sharpen…", Filter::Sharpen(Sharpen::default()));
        item(ui, "Clarity…", Filter::Clarity(Clarity::default()));
    });
    crate::panels::submenu(ui, "Noise", |ui| {
        item(ui, "Reduce noise (median)…", Filter::Median(Median::default()));
        item(ui, "Add noise…", Filter::AddNoise(AddNoise::default()));
    });
    crate::panels::submenu(ui, "Stylize", |ui| {
        item(ui, "Find edges", Filter::EdgeDetect);
        item(ui, "Emboss…", Filter::Emboss(Emboss::default()));
        item(ui, "Pixelate…", Filter::Pixelate(Pixelate::default()));
        item(ui, "Glow…", Filter::Glow(Glow::default()));
    });
    crate::panels::submenu(ui, "Photo", |ui| {
        item(ui, "Vignette…", Filter::Vignette(Vignette::default()));
        item(ui, "Dehaze…", Filter::Dehaze(Dehaze::default()));
    });
    out
}

/// A labelled slider; returns true when the value changed.
fn slider(ui: &mut egui::Ui, label: &str, v: &mut f32, range: std::ops::RangeInclusive<f32>) -> bool {
    ui.label(label);
    let r = ui.add(egui::Slider::new(v, range).clamping(egui::SliderClamping::Always));
    ui.end_row();
    r.changed()
}

fn slider_u32(ui: &mut egui::Ui, label: &str, v: &mut u32, range: std::ops::RangeInclusive<u32>) -> bool {
    ui.label(label);
    let r = ui.add(egui::Slider::new(v, range));
    ui.end_row();
    r.changed()
}

fn channel_pick(ui: &mut egui::Ui, c: &mut Channel) -> bool {
    let mut changed = false;
    ui.label("Channel");
    ui.horizontal(|ui| {
        for (ch, n) in [(Channel::Rgb, "RGB"), (Channel::Red, "Red"), (Channel::Green, "Green"), (Channel::Blue, "Blue")] {
            changed |= ui.selectable_value(c, ch, n).changed();
        }
    });
    ui.end_row();
    changed
}

/// The settings for one effect. Returns true if anything changed.
fn effect_settings(ui: &mut egui::Ui, e: &mut Effect, touch: bool) -> bool {
    let mut ch = false;
    egui::Grid::new("fx").num_columns(2).spacing(vec2(12.0, if touch { 12.0 } else { 6.0 })).show(ui, |ui| match e {
        Effect::Adjust(a) => match a {
            Adjustment::BrightnessContrast(s) => {
                ch |= slider(ui, "Brightness", &mut s.brightness, -100.0..=100.0);
                ch |= slider(ui, "Contrast", &mut s.contrast, -100.0..=100.0);
            }
            Adjustment::Exposure(s) => {
                ch |= slider(ui, "Exposure (stops)", &mut s.exposure_ev, -5.0..=5.0);
                ch |= slider(ui, "Offset", &mut s.offset, -0.5..=0.5);
                ch |= slider(ui, "Gamma", &mut s.gamma, 0.1..=9.99);
            }
            Adjustment::Levels(s) => {
                ch |= channel_pick(ui, &mut s.channel);
                ch |= slider(ui, "Input black", &mut s.in_black, 0.0..=254.0);
                ch |= slider(ui, "Input white", &mut s.in_white, 1.0..=255.0);
                ch |= slider(ui, "Midtones (gamma)", &mut s.gamma, 0.1..=9.99);
                ch |= slider(ui, "Output black", &mut s.out_black, 0.0..=255.0);
                ch |= slider(ui, "Output white", &mut s.out_white, 0.0..=255.0);
                if s.in_white <= s.in_black {
                    s.in_white = (s.in_black + 1.0).min(255.0);
                }
            }
            Adjustment::Curves(s) => {
                ch |= channel_pick(ui, &mut s.channel);
                ui.label("");
                ch |= curve_editor(ui, s, touch);
                ui.end_row();
            }
            Adjustment::HueSaturation(s) => {
                ch |= slider(ui, "Hue", &mut s.hue, -180.0..=180.0);
                ch |= slider(ui, "Saturation", &mut s.saturation, -100.0..=100.0);
                ch |= slider(ui, "Lightness", &mut s.lightness, -100.0..=100.0);
                ui.label("");
                ch |= ui.checkbox(&mut s.colorize, "Colorize").changed();
                ui.end_row();
            }
            Adjustment::Vibrance(s) => {
                ch |= slider(ui, "Vibrance", &mut s.vibrance, -100.0..=100.0);
                ch |= slider(ui, "Saturation", &mut s.saturation, -100.0..=100.0);
            }
            Adjustment::WhiteBalance(s) => {
                ch |= slider(ui, "Temperature (blue ↔ yellow)", &mut s.temperature, -100.0..=100.0);
                ch |= slider(ui, "Tint (green ↔ magenta)", &mut s.tint, -100.0..=100.0);
            }
            Adjustment::ColorBalance(s) => {
                for (name, t) in [("Shadows", &mut s.shadows), ("Midtones", &mut s.midtones), ("Highlights", &mut s.highlights)] {
                    ui.label(RichText::new(name).strong());
                    ui.end_row();
                    ch |= slider(ui, "Cyan ↔ Red", &mut t[0], -100.0..=100.0);
                    ch |= slider(ui, "Magenta ↔ Green", &mut t[1], -100.0..=100.0);
                    ch |= slider(ui, "Yellow ↔ Blue", &mut t[2], -100.0..=100.0);
                }
                ui.label("");
                ch |= ui.checkbox(&mut s.preserve_luminosity, "Keep brightness").changed();
                ui.end_row();
            }
            Adjustment::ShadowsHighlights(s) => {
                ch |= slider(ui, "Lift shadows", &mut s.shadows, 0.0..=100.0);
                ch |= slider(ui, "Recover highlights", &mut s.highlights, 0.0..=100.0);
            }
            Adjustment::BlackWhite(s) => {
                ch |= slider(ui, "Reds", &mut s.red, -200.0..=300.0);
                ch |= slider(ui, "Yellows", &mut s.yellow, -200.0..=300.0);
                ch |= slider(ui, "Greens", &mut s.green, -200.0..=300.0);
                ch |= slider(ui, "Cyans", &mut s.cyan, -200.0..=300.0);
                ch |= slider(ui, "Blues", &mut s.blue, -200.0..=300.0);
                ch |= slider(ui, "Magentas", &mut s.magenta, -200.0..=300.0);
            }
            Adjustment::ChannelMixer(s) => {
                for (name, row) in [("Red output", &mut s.red), ("Green output", &mut s.green), ("Blue output", &mut s.blue)] {
                    ui.label(RichText::new(name).strong());
                    ui.end_row();
                    ch |= slider(ui, "from Red %", &mut row[0], -200.0..=200.0);
                    ch |= slider(ui, "from Green %", &mut row[1], -200.0..=200.0);
                    ch |= slider(ui, "from Blue %", &mut row[2], -200.0..=200.0);
                    ch |= slider(ui, "Constant %", &mut row[3], -200.0..=200.0);
                }
                ui.label("");
                ch |= ui.checkbox(&mut s.monochrome, "Monochrome").changed();
                ui.end_row();
            }
            Adjustment::Threshold(s) => ch |= slider(ui, "Level", &mut s.level, 0.0..=255.0),
            Adjustment::Posterize(s) => ch |= slider_u32(ui, "Levels", &mut s.levels, 2..=255),
            Adjustment::Sepia(s) => ch |= slider(ui, "Amount", &mut s.amount, 0.0..=100.0),
            Adjustment::GradientMap(s) => {
                ui.label("Presets");
                ui.horizontal_wrapped(|ui| {
                    for (n, stops) in [
                        ("Black → white", vec![(0.0, [0, 0, 0]), (1.0, [255, 255, 255])]),
                        ("Duotone blue", vec![(0.0, [20, 30, 70]), (1.0, [250, 230, 190])]),
                        ("Sunset", vec![(0.0, [40, 10, 60]), (0.5, [220, 70, 60]), (1.0, [255, 220, 140])]),
                        ("Teal / orange", vec![(0.0, [10, 40, 50]), (0.5, [90, 140, 140]), (1.0, [255, 190, 120])]),
                    ] {
                        if ui.button(n).clicked() {
                            s.stops = stops;
                            ch = true;
                        }
                    }
                });
                ui.end_row();
                for (i, (pos, c)) in s.stops.iter_mut().enumerate() {
                    ui.label(format!("Stop {}", i + 1));
                    ui.horizontal(|ui| {
                        let mut c32 = Color32::from_rgb(c[0], c[1], c[2]);
                        if ui.color_edit_button_srgba(&mut c32).changed() {
                            *c = [c32.r(), c32.g(), c32.b()];
                            ch = true;
                        }
                        ch |= ui.add(egui::Slider::new(pos, 0.0..=1.0)).changed();
                    });
                    ui.end_row();
                }
                ui.label("");
                ch |= ui.checkbox(&mut s.reverse, "Reverse").changed();
                ui.end_row();
            }
            Adjustment::PhotoFilter(s) => {
                ui.label("Filter");
                ui.horizontal_wrapped(|ui| {
                    for (n, c) in [("Warming", [236, 138, 0]), ("Cooling", [0, 109, 255]), ("Sepia", [172, 122, 51]), ("Green", [25, 201, 25]), ("Magenta", [237, 1, 142])] {
                        if ui.selectable_label(s.color == c, n).clicked() {
                            s.color = c;
                            ch = true;
                        }
                    }
                    let mut c32 = Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
                    if ui.color_edit_button_srgba(&mut c32).changed() {
                        s.color = [c32.r(), c32.g(), c32.b()];
                        ch = true;
                    }
                });
                ui.end_row();
                ch |= slider(ui, "Density (%)", &mut s.density, 0.0..=100.0);
                ui.label("");
                ch |= ui.checkbox(&mut s.preserve_luminosity, "Keep brightness").changed();
                ui.end_row();
            }
            Adjustment::Invert | Adjustment::Desaturate => {}
        },
        Effect::Filter(f) => match f {
            Filter::GaussianBlur(s) => ch |= slider(ui, "Radius (px)", &mut s.radius, 0.1..=250.0),
            Filter::BoxBlur(s) => ch |= slider(ui, "Radius (px)", &mut s.radius, 0.0..=250.0),
            Filter::MotionBlur(s) => {
                ch |= slider(ui, "Angle (°)", &mut s.angle_deg, -180.0..=180.0);
                ch |= slider(ui, "Distance (px)", &mut s.distance, 0.0..=500.0);
            }
            Filter::RadialZoomBlur(s) => {
                ch |= slider(ui, "Amount", &mut s.amount, 0.0..=100.0);
                ch |= slider(ui, "Centre X", &mut s.center.0, 0.0..=1.0);
                ch |= slider(ui, "Centre Y", &mut s.center.1, 0.0..=1.0);
            }
            Filter::UnsharpMask(s) => {
                ch |= slider(ui, "Amount (%)", &mut s.amount, 0.0..=500.0);
                ch |= slider(ui, "Radius (px)", &mut s.radius, 0.1..=100.0);
                ch |= slider(ui, "Threshold", &mut s.threshold, 0.0..=255.0);
            }
            Filter::Sharpen(s) => ch |= slider(ui, "Amount", &mut s.amount, 0.0..=500.0),
            Filter::Median(s) => ch |= slider_u32(ui, "Radius (px)", &mut s.radius, 1..=10),
            Filter::AddNoise(s) => {
                ch |= slider(ui, "Amount", &mut s.amount, 0.0..=100.0);
                ui.label("");
                ch |= ui.checkbox(&mut s.monochrome, "Monochrome").changed();
                ui.end_row();
                ui.label("");
                if ui.button("New pattern").clicked() {
                    s.seed = s.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    ch = true;
                }
                ui.end_row();
            }
            Filter::EdgeDetect => {}
            Filter::Emboss(s) => {
                ch |= slider(ui, "Angle (°)", &mut s.angle_deg, -180.0..=180.0);
                ch |= slider(ui, "Height", &mut s.height, 1.0..=10.0);
                ch |= slider(ui, "Amount", &mut s.amount, 1.0..=500.0);
            }
            Filter::Pixelate(s) => ch |= slider_u32(ui, "Cell size (px)", &mut s.size, 2..=200),
            Filter::Vignette(s) => {
                ch |= slider(ui, "Amount (− darker, + lighter)", &mut s.amount, -100.0..=100.0);
                ch |= slider(ui, "Size", &mut s.size, 0.0..=100.0);
                ch |= slider(ui, "Roundness", &mut s.roundness, -100.0..=100.0);
                ch |= slider(ui, "Feather", &mut s.feather, 0.0..=100.0);
            }
            Filter::Clarity(s) => ch |= slider(ui, "Amount", &mut s.amount, -100.0..=100.0),
            Filter::Dehaze(s) => ch |= slider(ui, "Amount (− adds haze)", &mut s.amount, -100.0..=100.0),
            Filter::Glow(s) => {
                ch |= slider(ui, "Radius (px)", &mut s.radius, 1.0..=250.0);
                ch |= slider(ui, "Strength", &mut s.strength, 0.0..=100.0);
            }
        },
    });
    ch
}

/// Drag points to shape the curve; tap empty space to add a point; double-tap (or long-press) a point to remove it.
fn curve_editor(ui: &mut egui::Ui, c: &mut adjust::Curves, touch: bool) -> bool {
    let side = if touch { 300.0 } else { 256.0 };
    let grab = if touch { 22.0 } else { 9.0 };
    let (outer, resp) = ui.allocate_exact_size(vec2(side, side), Sense::click_and_drag());
    let p = ui.painter_at(outer);
    p.rect_filled(outer, 2.0, Color32::from_gray(25));
    // the graph sits inside a margin so the handles at 0 and 1 are fully visible and grabbable
    let rect = outer.shrink(grab / 2.0 + 1.0);
    p.rect_stroke(rect, 0.0, egui::Stroke::new(1.0, Color32::from_gray(60)), egui::StrokeKind::Outside);
    for i in 1..4 {
        let f = i as f32 / 4.0;
        p.vline(rect.left() + rect.width() * f, rect.y_range(), egui::Stroke::new(1.0, Color32::from_gray(55)));
        p.hline(rect.x_range(), rect.top() + rect.height() * f, egui::Stroke::new(1.0, Color32::from_gray(55)));
    }
    p.line_segment([rect.left_bottom(), rect.right_top()], egui::Stroke::new(1.0, Color32::from_gray(70)));
    let to_screen = |(x, y): (f32, f32)| egui::pos2(rect.left() + x * rect.width(), rect.bottom() - y * rect.height());
    let to_curve = |s: egui::Pos2| (((s.x - rect.left()) / rect.width()).clamp(0.0, 1.0), ((rect.bottom() - s.y) / rect.height()).clamp(0.0, 1.0));
    let lut = c.lut();
    let line: Vec<egui::Pos2> = (0..256).map(|i| to_screen((i as f32 / 255.0, lut[i] as f32 / 255.0))).collect();
    p.add(egui::Shape::line(line, egui::Stroke::new(2.0, Color32::WHITE)));
    let id = ui.scope_id().with("curve-drag");
    let mut changed = false;
    if c.points.is_empty() {
        c.points = vec![(0.0, 0.0), (1.0, 1.0)];
    }
    let nearest = |pos: egui::Pos2, pts: &[(f32, f32)]| {
        pts.iter().enumerate().map(|(i, q)| (i, to_screen(*q).distance(pos))).filter(|(_, d)| *d <= grab).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(i, _)| i)
    };
    if let Some(pos) = resp.interact_pointer_pos() {
        if resp.drag_started() {
            let i = nearest(pos, &c.points).unwrap_or_else(|| {
                c.points.push(to_curve(pos));
                c.points.len() - 1
            });
            ui.data_mut(|d| d.insert_temp(id, i));
        }
        if resp.dragged() {
            if let Some(i) = ui.data(|d| d.get_temp::<usize>(id)) {
                if i < c.points.len() {
                    c.points[i] = to_curve(pos);
                    changed = true;
                }
            }
        }
        if resp.double_clicked() || resp.long_touched() {
            if let Some(i) = nearest(pos, &c.points) {
                if c.points.len() > 2 {
                    c.points.remove(i);
                    changed = true;
                }
            }
        } else if resp.clicked() && nearest(pos, &c.points).is_none() {
            c.points.push(to_curve(pos));
            changed = true;
        }
    }
    if resp.drag_stopped() {
        c.points.sort_by(|a, b| a.0.total_cmp(&b.0));
        changed = true;
    }
    for q in &c.points {
        p.circle(to_screen(*q), grab / 2.0, Color32::WHITE, egui::Stroke::new(1.0, Color32::BLACK));
    }
    if changed {
        c.points.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    changed
}

// Set each frame: phone-sized window, so dialogs become full-width panels at the bottom.
thread_local! {
    pub static LAST_SCREEN: std::cell::Cell<egui::Vec2> = const { std::cell::Cell::new(egui::Vec2::new(400.0, 800.0)) };
}

pub static COMPACT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn compact() -> bool {
    COMPACT.load(std::sync::atomic::Ordering::Relaxed)
}

/// On a phone: full width, along the bottom (the photo stays visible above), scrolling if tall.
fn phone_window<'a>(w: egui::Window<'a>, ctx: &egui::Context, key: &str) -> egui::Window<'a> {
    let screen = ctx.content_rect();
    // its own remembered size/position, separate from the desktop window's
    let w = w.id(egui::Id::unique(("phone-dialog", key)));
    let wd = screen.width() - 26.0;
    w.anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -6.0)).min_width(wd).max_width(wd).min_height(screen.height() * 0.42).max_height(screen.height() * 0.5).vscroll(true)
}

/// A dialog that sits to the side on desktop (so the picture shows) and along the bottom on a phone.
fn side_window<'a>(title: impl Into<egui::WidgetText>, ctx: &egui::Context, from_right: f32) -> egui::Window<'a> {
    let title: egui::WidgetText = title.into();
    let key = title.text().to_string();
    let w = egui::Window::new(title).collapsible(false).resizable(false);
    if compact() { phone_window(w, ctx, &key) } else { w.default_pos(ctx.content_rect().right_top() + vec2(-from_right, 90.0)) }
}

fn window(title: &str) -> egui::Window<'_> {
    let w = egui::Window::new(title).collapsible(false).resizable(false);
    if compact() {
        // the context isn't to hand here; the screen size is read from the last frame
        let screen = LAST_SCREEN.with(|s| s.get());
        let wd = screen.x - 26.0;
        return w.id(egui::Id::unique(("phone-dialog", title))).anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -6.0)).min_width(wd).max_width(wd).min_height(screen.y * 0.3).max_height(screen.y * 0.55).vscroll(true);
    }
    w.anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
}

fn ok_cancel(ui: &mut egui::Ui, ok: &str, touch: bool) -> (bool, bool) {
    let size = vec2(110.0, if touch { 48.0 } else { 28.0 });
    ui.add_space(8.0);
    let mut r = (false, false);
    ui.horizontal(|ui| {
        r.0 = ui.add(egui::Button::new(RichText::new(ok).strong()).min_size(size)).clicked();
        r.1 = ui.add(egui::Button::new("Cancel").min_size(size)).clicked();
    });
    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter)) && !ui.ctx().egui_wants_keyboard_input();
    let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
    (r.0 || enter, r.1 || esc)
}

/// New text that never got words (its dialog was replaced or closed some other way): take the empty layer out again.
fn drop_orphan_text(app: &mut App) {
    let editing = match &app.dialog {
        Some(Dialog::Text { layer_id, .. }) => Some(*layer_id),
        _ => None,
    };
    for t in &mut app.tabs {
        let n = t.doc.layers.len();
        if n > 1 && t.doc.layers.iter().any(|l| Some(l.id) != editing && l.text.as_ref().is_some_and(|x| x.text.is_empty())) {
            let active_id = t.doc.active_layer().id;
            t.doc.layers.retain(|l| Some(l.id) == editing || !l.text.as_ref().is_some_and(|x| x.text.is_empty()));
            if t.doc.layers.is_empty() {
                continue; // (can't happen: n > 1 and only empty text goes)
            }
            t.doc.active = t.doc.layers.iter().position(|l| l.id == active_id).unwrap_or(t.doc.active.min(t.doc.layers.len() - 1));
            t.refresh();
        }
    }
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    drop_orphan_text(app);
    // "Auto levels" from the menu: computed and applied in one go
    if ctx.data_mut(|d| d.remove_temp::<bool>(egui::Id::unique("auto-levels"))).is_some() {
        if let Some(t) = app.tab() {
            let levels = adjust::auto_levels(&t.doc.active_layer().pixels);
            app.cancel_preview();
            app.apply_effect(ctx, Effect::Adjust(Adjustment::Levels(levels)));
        }
    }
    let Some(mut dialog) = app.dialog.take() else { return };
    let touch = app.touch_mode;
    let mut keep = true;
    match &mut dialog {
        Dialog::NewImage { w, h, bg } => {
            window("New picture").show(ctx, |ui| {
                egui::Grid::new("new").num_columns(2).show(ui, |ui| {
                    ui.label("Width");
                    ui.add(egui::DragValue::new(w).range(1..=30000).suffix(" px"));
                    ui.end_row();
                    ui.label("Height");
                    ui.add(egui::DragValue::new(h).range(1..=30000).suffix(" px"));
                    ui.end_row();
                    ui.label("Preset");
                    ui.horizontal_wrapped(|ui| {
                        for (n, pw, ph) in [("HD", 1920, 1080), ("4K", 3840, 2160), ("Square", 2048, 2048), ("A4 300dpi", 2480, 3508), ("Instagram", 1080, 1350)] {
                            if ui.button(n).clicked() {
                                (*w, *h) = (pw, ph);
                            }
                        }
                    });
                    ui.end_row();
                    ui.label("Background");
                    ui.horizontal(|ui| {
                        ui.selectable_value(bg, Background::White, "White");
                        ui.selectable_value(bg, Background::Black, "Black");
                        ui.selectable_value(bg, Background::Transparent, "Transparent");
                        ui.selectable_value(bg, Background::Primary, "Primary colour");
                    });
                    ui.end_row();
                });
                let (ok, cancel) = ok_cancel(ui, "Create", touch);
                if ok {
                    let c = match bg {
                        Background::White => [255, 255, 255, 255],
                        Background::Black => [0, 0, 0, 255],
                        Background::Transparent => [0, 0, 0, 0],
                        Background::Primary => app.primary,
                    };
                    app.new_document(*w, *h, c);
                }
                keep = !(ok || cancel);
            });
        }
        Dialog::Resize { w, h, orig, keep: ratio, how } => {
            window("Resize picture").show(ctx, |ui| {
                let aspect = orig.0 as f64 / orig.1 as f64;
                egui::Grid::new("resize").num_columns(2).show(ui, |ui| {
                    ui.label("Width");
                    if ui.add(egui::DragValue::new(w).range(1..=30000).suffix(" px")).changed() && *ratio {
                        *h = ((*w as f64 / aspect).round() as u32).max(1);
                    }
                    ui.end_row();
                    ui.label("Height");
                    if ui.add(egui::DragValue::new(h).range(1..=30000).suffix(" px")).changed() && *ratio {
                        *w = ((*h as f64 * aspect).round() as u32).max(1);
                    }
                    ui.end_row();
                    ui.label("Percent");
                    let mut pct = *w as f32 / orig.0 as f32 * 100.0;
                    if ui.add(egui::DragValue::new(&mut pct).range(1.0..=1000.0).suffix("%").speed(1.0)).changed() {
                        *w = ((orig.0 as f32 * pct / 100.0).round() as u32).max(1);
                        *h = ((orig.1 as f32 * pct / 100.0).round() as u32).max(1);
                    }
                    ui.end_row();
                    ui.label("");
                    ui.checkbox(ratio, "Keep proportions");
                    ui.end_row();
                    ui.label("Quality");
                    egui::ComboBox::from_id_salt("resample").selected_text(how.name()).show_ui(ui, |ui| {
                        for r in Resample::ALL {
                            ui.selectable_value(how, r, r.name());
                        }
                    });
                    ui.end_row();
                });
                ui.label(RichText::new(format!("Was {} × {}", orig.0, orig.1)).weak());
                let (ok, cancel) = ok_cancel(ui, "Resize", touch);
                if ok && (*w, *h) != *orig {
                    let (w, h, how) = (*w, *h, *how);
                    app.edit_in_background(ctx, "Resize", move |d| transform::resize(d, w, h, how).map_err(|e| e.to_string()));
                }
                keep = !(ok || cancel);
            });
        }
        Dialog::Canvas { w, h, orig, anchor } => {
            window("Canvas size").show(ctx, |ui| {
                egui::Grid::new("canvas").num_columns(2).show(ui, |ui| {
                    ui.label("Width");
                    ui.add(egui::DragValue::new(w).range(1..=30000).suffix(" px"));
                    ui.end_row();
                    ui.label("Height");
                    ui.add(egui::DragValue::new(h).range(1..=30000).suffix(" px"));
                    ui.end_row();
                    ui.label("Keep the picture at");
                    egui::Grid::new("anchor").spacing(vec2(2.0, 2.0)).show(ui, |ui| {
                        for ay in 0..3u8 {
                            for ax in 0..3u8 {
                                let on = anchor.0 == ax && anchor.1 == ay;
                                if ui.add(egui::Button::new(if on { "●" } else { "○" }).min_size(vec2(if touch { 40.0 } else { 24.0 }, if touch { 40.0 } else { 24.0 }))).clicked() {
                                    *anchor = Anchor(ax, ay);
                                }
                            }
                            ui.end_row();
                        }
                    });
                    ui.end_row();
                });
                ui.label(RichText::new("New area of the bottom layer is filled with the secondary colour.").weak());
                let (ok, cancel) = ok_cancel(ui, "Change", touch);
                if ok && (*w, *h) != *orig {
                    let (w, h, a, fill) = (*w, *h, *anchor, app.secondary);
                    app.edit_in_background(ctx, "Canvas size", move |d| transform::canvas_size(d, w, h, a, fill).map_err(|e| e.to_string()));
                }
                keep = !(ok || cancel);
            });
        }
        Dialog::Rotate { degrees, expand } => {
            window("Rotate").show(ctx, |ui| {
                ui.add(egui::Slider::new(degrees, -180.0..=180.0).suffix("°").step_by(0.1));
                ui.horizontal(|ui| {
                    for d in [-90.0, -45.0, -1.0, -0.1, 0.1, 1.0, 45.0, 90.0] {
                        if ui.button(format!("{d:+}")).clicked() {
                            *degrees = (*degrees + d).clamp(-180.0, 180.0);
                        }
                    }
                });
                ui.checkbox(expand, "Enlarge the canvas to fit (otherwise corners are cut off)");
                let (ok, cancel) = ok_cancel(ui, "Rotate", touch);
                if ok && *degrees != 0.0 {
                    let (deg, ex, fill) = (*degrees, *expand, app.secondary);
                    app.edit_in_background(ctx, "Rotate", move |d| transform::rotate(d, deg, ex, fill).map_err(|e| e.to_string()));
                }
                keep = !(ok || cancel);
            });
        }
        Dialog::Feather(r) => {
            window("Feather selection").show(ctx, |ui| {
                ui.add(egui::Slider::new(r, 0.5..=200.0).suffix(" px").logarithmic(true));
                let (ok, cancel) = ok_cancel(ui, "Feather", touch);
                if ok {
                    let r = *r;
                    app.edit_in_background(ctx, "Feather", move |d| {
                        let s = d.selection.clone().ok_or("Nothing is selected.")?;
                        d.selection = Some(Arc::new(selection::feather(&s, r)));
                        Ok(())
                    });
                }
                keep = !(ok || cancel);
            });
        }
        Dialog::Grow(n) => {
            window("Grow or shrink selection").show(ctx, |ui| {
                ui.add(egui::Slider::new(n, -100..=100).suffix(" px"));
                let (ok, cancel) = ok_cancel(ui, "Change", touch);
                if ok && *n != 0 {
                    let n = *n;
                    app.edit_in_background(ctx, if n > 0 { "Grow selection" } else { "Shrink selection" }, move |d| {
                        let s = d.selection.clone().ok_or("Nothing is selected.")?;
                        let g = selection::grow(&s, n);
                        d.selection = (!g.as_raw().iter().all(|&v| v == 0)).then(|| Arc::new(g));
                        Ok(())
                    });
                }
                keep = !(ok || cancel);
            });
        }
        Dialog::LayerStyle { layer_id, entries, before, open } => {
            use brightwork_core::effects::LayerEffect as E;
            use brightwork_core::shapes::StrokePosition;
            let mut ok = false;
            let mut cancel = false;
            let mut changed = false;
            side_window("Layer style", ctx, 460.0).show(ctx, |ui| {
                let body = |ui: &mut egui::Ui| {
                    if compact() {
                        // phone: tick box + a drop-down to pick the effect, instead of a tall list
                        ui.horizontal(|ui| {
                            let i = *open;
                            changed |= ui.checkbox(&mut entries[i].enabled, "").changed();
                            egui::ComboBox::from_id_salt("fx-pick").selected_text(fx_label(&entries[i].effect)).width(200.0).show_ui(ui, |ui| {
                                for (k, e) in entries.iter().enumerate() {
                                    let mark = if e.enabled { "✔ " } else { "" };
                                    ui.selectable_value(open, k, format!("{mark}{}", fx_label(&e.effect)));
                                }
                            });
                        });
                    } else {
                    ui.vertical(|ui| {
                        for (i, e) in entries.iter_mut().enumerate() {
                            ui.horizontal(|ui| {
                                changed |= ui.checkbox(&mut e.enabled, "").changed();
                                let name = match e.effect {
                                    E::DropShadow { .. } => "Drop shadow",
                                    E::OuterGlow { .. } => "Outer glow",
                                    E::InnerShadow { .. } => "Inner shadow",
                                    E::InnerGlow { .. } => "Inner glow",
                                    E::Stroke { .. } => "Outline",
                                    E::ColorOverlay { .. } => "Colour overlay",
                                };
                                if ui.add(egui::Button::selectable(*open == i, name).min_size(vec2(130.0, if touch { 40.0 } else { 0.0 }))).clicked() {
                                    *open = i;
                                }
                            });
                        }
                    });
                    }
                    ui.separator();
                    ui.vertical(|ui| {
                        if !compact() {
                            ui.set_min_width(300.0);
                        }
                        let e = &mut entries[*open];
                        let before_fx = e.effect.clone();
                        egui::Grid::new("fx-style").num_columns(2).spacing(vec2(10.0, if touch { 12.0 } else { 6.0 })).show(ui, |ui| {
                            let colour = |ui: &mut egui::Ui, c: &mut [u8; 4]| {
                                ui.label("Colour");
                                let mut c32 = Color32::from_rgb(c[0], c[1], c[2]);
                                if ui.color_edit_button_srgba(&mut c32).changed() {
                                    *c = [c32.r(), c32.g(), c32.b(), 255];
                                }
                                ui.end_row();
                            };
                            let pct = |ui: &mut egui::Ui, label: &str, v: &mut f32| {
                                ui.label(label);
                                let mut x = *v * 100.0;
                                if ui.add(egui::Slider::new(&mut x, 0.0..=100.0).suffix("%").integer()).changed() {
                                    *v = x / 100.0;
                                }
                                ui.end_row();
                            };
                            match &mut e.effect {
                                E::DropShadow { color, opacity, angle_deg, distance, size, spread } | E::InnerShadow { color, opacity, angle_deg, distance, size, spread } => {
                                    colour(ui, color);
                                    pct(ui, "Opacity", opacity);
                                    slider(ui, "Angle (°)", angle_deg, -180.0..=180.0);
                                    slider(ui, "Distance (px)", distance, 0.0..=500.0);
                                    slider(ui, "Spread (%)", spread, 0.0..=100.0);
                                    slider(ui, "Size (px)", size, 0.0..=250.0);
                                }
                                E::OuterGlow { color, opacity, size, spread } => {
                                    colour(ui, color);
                                    pct(ui, "Opacity", opacity);
                                    slider(ui, "Spread (%)", spread, 0.0..=100.0);
                                    slider(ui, "Size (px)", size, 0.0..=250.0);
                                }
                                E::InnerGlow { color, opacity, size } => {
                                    colour(ui, color);
                                    pct(ui, "Opacity", opacity);
                                    slider(ui, "Size (px)", size, 0.0..=250.0);
                                }
                                E::Stroke { color, width, position } => {
                                    colour(ui, color);
                                    slider(ui, "Width (px)", width, 1.0..=250.0);
                                    ui.label("Position");
                                    ui.horizontal(|ui| {
                                        ui.selectable_value(position, StrokePosition::Outside, "Outside");
                                        ui.selectable_value(position, StrokePosition::Centre, "Centre");
                                        ui.selectable_value(position, StrokePosition::Inside, "Inside");
                                    });
                                    ui.end_row();
                                }
                                E::ColorOverlay { color, opacity } => {
                                    colour(ui, color);
                                    pct(ui, "Opacity", opacity);
                                }
                            }
                        });
                        if e.effect != before_fx {
                            // touching a setting turns that style on
                            e.enabled = true;
                            changed = true;
                        }
                    });
                };
                if compact() {
                    ui.vertical(body);
                } else {
                    ui.horizontal(body);
                }
                (ok, cancel) = ok_cancel(ui, "OK", touch);
            });
            let id = *layer_id;
            if changed {
                if let Some(t) = app.tab_mut() {
                    if let Some(l) = t.doc.layers.iter_mut().find(|l| l.id == id) {
                        l.effects = entries.iter().filter(|e| e.enabled).cloned().collect();
                    }
                    t.refresh();
                }
            }
            if ok || cancel {
                keep = false;
                if let Some(t) = app.tab_mut() {
                    let before = std::mem::replace(before, Document::new(1, 1, [0; 4]).unwrap());
                    if ok {
                        t.commit("Layer style", before);
                    } else {
                        t.doc = before;
                        t.refresh();
                    }
                }
            }
        }
        Dialog::ColorRange { color, fuzz, image, before, shown } => {
            let mut ok = false;
            let mut cancel = false;
            window("Select by colour").show(ctx, |ui| {
                egui::Grid::new("cr").num_columns(2).show(ui, |ui| {
                    ui.label("Colour");
                    ui.horizontal(|ui| {
                        let mut c32 = Color32::from_rgb(color[0], color[1], color[2]);
                        if ui.color_edit_button_srgba(&mut c32).changed() {
                            *color = [c32.r(), c32.g(), c32.b()];
                        }
                        if ui.button("Use primary colour").clicked() {
                            *color = [app.primary[0], app.primary[1], app.primary[2]];
                        }
                    });
                    ui.end_row();
                    ui.label("Fuzziness");
                    ui.add(egui::Slider::new(fuzz, 1.0..=200.0));
                    ui.end_row();
                });
                ui.label(RichText::new("Tip: pick the colour with the eyedropper first; it becomes the primary colour.").weak());
                (ok, cancel) = ok_cancel(ui, "Select", touch);
            });
            if *shown != Some((*color, *fuzz)) && !cancel {
                *shown = Some((*color, *fuzz));
                let m = selection::color_range(image, *color, *fuzz);
                if let Some(t) = app.tab_mut() {
                    t.doc.selection = (!m.as_raw().iter().all(|&v| v == 0)).then(|| Arc::new(m));
                    t.refresh();
                }
            }
            if ok || cancel {
                keep = false;
                if let Some(t) = app.tab_mut() {
                    let before = std::mem::replace(before, Document::new(1, 1, [0; 4]).unwrap());
                    if ok {
                        t.commit("Select colour range", before);
                    } else {
                        t.doc = before;
                        t.refresh();
                    }
                }
            }
        }
        Dialog::AdjustLayer { layer_id, effect, before, label } => {
            let mut ok = false;
            let mut cancel = false;
            let mut changed = false;
            side_window(format!("{} (adjustment layer)", effect.name()), ctx, 420.0).show(ctx, |ui| {
                changed = effect_settings(ui, effect, touch);
                ui.label(RichText::new("Changes everything below this layer. Paint on its mask (black hides) to limit where.").weak());
                (ok, cancel) = ok_cancel(ui, "OK", touch);
            });
            let id = *layer_id;
            if let (true, Some(t), Effect::Adjust(a)) = (changed, app.tab_mut(), &*effect) {
                if let Some(l) = t.doc.layers.iter_mut().find(|l| l.id == id) {
                    l.adjustment = Some(a.clone());
                }
                t.refresh();
            }
            if ok || cancel {
                keep = false;
                if let Some(t) = app.tab_mut() {
                    let before = std::mem::replace(before, Document::new(1, 1, [0; 4]).unwrap());
                    if ok {
                        t.commit(label, before);
                    } else {
                        t.doc = before;
                        t.refresh();
                    }
                }
            }
        }
        Dialog::Effect { effect, sent, preview } => {
            let title = effect.name().to_string();
            let mut ok = false;
            let mut cancel = false;
            side_window(title, ctx, 420.0).show(ctx, |ui| {
                effect_settings(ui, effect, touch);
                ui.horizontal(|ui| {
                    ui.checkbox(preview, "Preview");
                    if ui.button("Reset").clicked() {
                        *effect = match effect {
                            Effect::Adjust(a) => Effect::Adjust(reset_adjust(a)),
                            Effect::Filter(f) => Effect::Filter(reset_filter(f)),
                        };
                    }
                    if app.preview_job.is_some() {
                        ui.spinner();
                    }
                });
                if app.tab().is_some_and(|t| t.doc.selection.is_some()) {
                    ui.label(RichText::new("Applies inside the selection.").weak());
                }
                (ok, cancel) = ok_cancel(ui, "Apply", touch);
            });
            if ok {
                app.apply_effect(ctx, effect.clone());
                keep = false;
            } else if cancel {
                app.cancel_preview();
                keep = false;
            } else if *preview {
                // send the newest settings once the previous preview is done (so slider drags don't pile up work)
                if sent.as_ref() != Some(effect) && app.preview_job.is_none() {
                    *sent = Some(effect.clone());
                    app.request_preview(ctx, effect.clone());
                }
            } else if sent.is_some() {
                *sent = None;
                app.cancel_preview();
            }
        }
        Dialog::Text { layer_id, data, before, label } => {
            let fonts = app.fonts.get_or_insert_with(text::system_fonts).clone();
            let mut ok = false;
            let mut cancel = false;
            side_window(if *label == "Text" { "Add text" } else { "Edit text" }, ctx, 440.0).show(ctx, |ui| {
                let r = ui.add(egui::TextEdit::multiline(&mut data.text).desired_rows(3).desired_width(if compact() { f32::INFINITY } else { 380.0 }).hint_text("Type here"));
                // the words get the keyboard as soon as the dialog opens
                let fid = egui::Id::new(("text-focus", *layer_id));
                if ui.data(|d| d.get_temp::<bool>(fid)).is_none() {
                    r.request_focus();
                    ui.data_mut(|d| d.insert_temp(fid, true));
                }
                let st = &mut data.style;
                egui::Grid::new("text").num_columns(2).show(ui, |ui| {
                    ui.label("Font");
                    egui::ComboBox::from_id_salt("font").selected_text(data.font_name.clone()).height(400.0).width(if compact() { 200.0 } else { 260.0 }).show_ui(ui, |ui| {
                        if ui.selectable_label(data.font.is_none(), "Built-in (Ubuntu Light)").clicked() {
                            data.font = None;
                            data.font_name = "Built-in (Ubuntu Light)".into();
                        }
                        for f in &fonts {
                            if ui.selectable_label(data.font.as_ref() == Some(&f.1), &f.0).clicked() {
                                data.font = Some(f.1.clone());
                                data.font_name = f.0.clone();
                            }
                        }
                    });
                    ui.end_row();
                    ui.label("Colour");
                    ui.color_edit_button_srgba_unmultiplied(&mut st.color);
                    ui.end_row();
                    ui.label("Size");
                    ui.add(egui::Slider::new(&mut st.size, 4.0..=1000.0).logarithmic(true).suffix(" px"));
                    ui.end_row();
                    ui.label("Line spacing");
                    ui.add(egui::Slider::new(&mut st.line_spacing, 0.5..=3.0));
                    ui.end_row();
                    ui.label("Letter spacing");
                    ui.add(egui::Slider::new(&mut st.letter_spacing, -20.0..=100.0).suffix(" px"));
                    ui.end_row();
                    ui.label("Align");
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut st.align, Align::Left, "Left");
                        ui.selectable_value(&mut st.align, Align::Center, "Centre");
                        ui.selectable_value(&mut st.align, Align::Right, "Right");
                    });
                    ui.end_row();
                });
                ui.label(RichText::new("Stays editable: tap it again with the Text tool. Move it with the Move tool.").weak());
                (ok, cancel) = ok_cancel(ui, "OK", touch);
            });
            let id = *layer_id;
            let mut remember = None;
            // the tab holding this layer (even if another tab is showing now); gone (undone) = close
            let Some(t) = app.tabs.iter_mut().find(|t| t.doc.layers.iter().any(|l| l.id == id)) else {
                return;
            };
            {
                if let Some(l) = t.doc.layers.iter_mut().find(|l| l.id == id) {
                    if l.text.as_ref() != Some(data) {
                        l.text = Some(data.clone());
                        l.name = data.text.lines().next().filter(|s| !s.trim().is_empty()).unwrap_or("Text").chars().take(24).collect();
                        l.render_text();
                        t.refresh();
                    }
                }
                if ok || cancel {
                    keep = false;
                    let before = std::mem::replace(before, Document::new(1, 1, [0; 4]).unwrap());
                    if ok && !data.text.trim().is_empty() {
                        t.commit(label, before);
                        remember = Some(data.clone());
                    } else {
                        t.doc = before;
                        t.refresh();
                    }
                }
            }
            // the next new text starts with these settings
            if !keep {
                ctx.data_mut(|d| d.remove::<bool>(egui::Id::new(("text-focus", id))));
            }
            if let Some(d) = remember {
                app.text_sized = true;
                app.settings.text = d.style.clone();
                app.settings.font = d.font.clone().map(|p| (d.font_name.clone(), p));
            }
        }
        Dialog::RenameLayer(name) => {
            window("Rename layer").show(ctx, |ui| {
                let r = ui.text_edit_singleline(name);
                r.request_focus();
                let (ok, cancel) = ok_cancel(ui, "Rename", touch);
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ok || enter) && !name.trim().is_empty() {
                    let n = name.trim().to_string();
                    app.edit("Rename layer", |d| {
                        d.active_layer_mut().name = n;
                        Ok(true)
                    });
                }
                keep = !(ok || cancel || enter);
            });
        }
        Dialog::JpegQuality(path) => {
            window("JPEG quality").show(ctx, |ui| {
                ui.add(egui::Slider::new(&mut app.export.jpeg_quality, 1..=100));
                ui.label(RichText::new("90 is a good balance. JPEG has no transparency: see-through areas become white.").weak());
                let (ok, cancel) = ok_cancel(ui, "Export", touch);
                if ok {
                    app.write(ctx, path.clone(), false);
                }
                keep = !(ok || cancel);
            });
        }
        Dialog::Recover(files) => {
            window("Recover unsaved work").show(ctx, |ui| {
                ui.label("Brightwork didn't close properly last time. These were autosaved:");
                for (name, _) in files.iter() {
                    ui.label(format!("• {name}"));
                }
                let size = vec2(150.0, if touch { 48.0 } else { 28.0 });
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new("Open them").strong()).min_size(size)).clicked() {
                        for (_, p) in files.iter() {
                            app.open_path(ctx, p.clone());
                        }
                        keep = false;
                    }
                    if ui.add(egui::Button::new("Discard").min_size(size)).clicked() {
                        for (_, p) in files.iter() {
                            let _ = std::fs::remove_file(p);
                        }
                        keep = false;
                    }
                });
            });
        }
        Dialog::Browse { dir, entries } => {
            let mut go: Option<PathBuf> = None;
            let mut open: Option<PathBuf> = None;
            let mut close = false;
            let entries = entries.get_or_insert_with(|| list_dir(dir));
            let screen = ctx.content_rect();
            egui::Window::new("Open a picture")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
                .fixed_size(vec2((screen.width() - 40.0).min(560.0), (screen.height() - 160.0).min(700.0)))
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (name, p) in crate::platform::browse_places() {
                            if ui.selectable_label(*dir == p, name).clicked() {
                                go = Some(p);
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui.add_enabled(dir.parent().is_some(), egui::Button::new("⬆ Up")).clicked() {
                            go = dir.parent().map(Path::to_path_buf);
                        }
                        ui.label(RichText::new(dir.display().to_string()).weak());
                    });
                    ui.separator();
                    let row = if touch { 52.0 } else { 26.0 };
                    egui::ScrollArea::vertical().max_height(ui.available_height() - row - 20.0).show(ui, |ui| match entries {
                        Ok(list) if list.is_empty() => {
                            ui.label("No pictures here.");
                        }
                        Ok(list) => {
                            for (name, p, is_dir) in list.iter() {
                                let label = if *is_dir { format!("📁  {name}") } else { format!("🖼  {name}") };
                                if ui.add_sized(vec2(ui.available_width(), row), egui::Button::new(label).wrap_mode(egui::TextWrapMode::Truncate)).clicked() {
                                    if *is_dir {
                                        go = Some(p.clone());
                                    } else {
                                        open = Some(p.clone());
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            ui.label(e.as_str());
                            if ui.button("Allow access to photos").clicked() {
                                crate::platform::request_photo_access();
                                go = Some(dir.clone());
                            }
                        }
                    });
                    ui.separator();
                    close = ui.add(egui::Button::new("Cancel").min_size(vec2(120.0, row))).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape));
                });
            if let Some(p) = go {
                *dir = p;
                *entries = list_dir(dir);
            }
            if let Some(p) = open {
                app.open_path(ctx, p);
                keep = false;
            }
            if close {
                keep = false;
            }
        }
        Dialog::ExportFormat(stem) => {
            window("Export picture").show(ctx, |ui| {
                ui.label("Saved to Pictures/Brightwork, so it shows in your Gallery.");
                let size = vec2(110.0, if touch { 52.0 } else { 28.0 });
                let mut pick = None;
                ui.horizontal_wrapped(|ui| {
                    for (label, ext) in [("PNG", "png"), ("JPEG", "jpg"), ("WebP", "webp"), ("SVG", "svg")] {
                        if ui.add(egui::Button::new(label).min_size(size)).clicked() {
                            pick = Some(ext);
                        }
                    }
                });
                if let Some(ext) = pick {
                    if let Some(p) = crate::platform::pick_save(None, &format!("{stem}.{ext}"), &[]) {
                        app.export_to(ctx, p);
                    } else {
                        app.error("Couldn't create the Pictures/Brightwork folder.");
                    }
                }
                let cancel = ui.add(egui::Button::new("Cancel").min_size(size)).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape));
                keep = pick.is_none() && !cancel;
            });
        }
        Dialog::Help => {
            window("Touch and keyboard shortcuts").show(ctx, |ui| {
                egui::Grid::new("help").striped(true).show(ui, |ui| {
                    for (a, b) in [
                        ("Pinch", "Zoom"),
                        ("Two-finger drag", "Pan"),
                        ("Two-finger tap", "Undo"),
                        ("Three-finger tap", "Redo"),
                        ("Pen", "Pressure changes brush size (set under Pen)"),
                        ("Long-press a swatch", "Set the secondary colour"),
                        ("Long-press a layer", "Rename it"),
                        ("Mouse wheel / Ctrl+scroll", "Zoom around the pointer"),
                        ("Space+drag, middle drag", "Pan"),
                        ("Ctrl+Z / Ctrl+Y", "Undo / redo"),
                        ("Ctrl+O, Ctrl+S, Ctrl+E", "Open, save project, export"),
                        ("Ctrl+A, Ctrl+D, Ctrl+Shift+I", "Select all, deselect, invert"),
                        ("Ctrl+C, Ctrl+X, Ctrl+V", "Copy, cut, paste as layer"),
                        ("Ctrl+J, Ctrl+Shift+N", "Duplicate layer, new layer"),
                        ("[ and ]", "Brush size"),
                        ("Ctrl+0, Ctrl+1", "Fit, 100%"),
                        ("Shift while dragging", "Square/circle selection, 45° gradient, keep crop shape"),
                        ("Alt+click (clone stamp)", "Set the clone source"),
                        ("Tool keys", "H M E L W C B X S G D I T V"),
                    ] {
                        ui.label(RichText::new(a).strong());
                        ui.label(b);
                        ui.end_row();
                    }
                });
                keep = !ui.button("Close").clicked() && !ui.input(|i| i.key_pressed(egui::Key::Escape));
            });
        }
        Dialog::About => {
            window("About Brightwork").show(ctx, |ui| {
                ui.heading("Brightwork");
                ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                ui.label("A layered photo editor written in Rust.");
                ui.label(RichText::new("Built-in font: Ubuntu Light (Ubuntu Font Licence).").weak());
                keep = !ui.button("Close").clicked() && !ui.input(|i| i.key_pressed(egui::Key::Escape));
            });
        }
    }
    if keep && app.dialog.is_none() {
        app.dialog = Some(dialog);
    }
}

fn fx_label(e: &brightwork_core::effects::LayerEffect) -> &'static str {
    use brightwork_core::effects::LayerEffect as E;
    match e {
        E::DropShadow { .. } => "Drop shadow",
        E::OuterGlow { .. } => "Outer glow",
        E::InnerShadow { .. } => "Inner shadow",
        E::InnerGlow { .. } => "Inner glow",
        E::Stroke { .. } => "Outline",
        E::ColorOverlay { .. } => "Colour overlay",
    }
}

/// Folders first, then pictures and projects, by name. Hidden files are skipped.
fn list_dir(dir: &Path) -> Result<Vec<(String, PathBuf, bool)>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            "Brightwork isn't allowed to see your photos yet.".to_string()
        } else {
            format!("Can't open this folder: {e}")
        }
    })?;
    let exts = brightwork_core::io::OPEN_EXTS;
    let mut v: Vec<(String, PathBuf, bool)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                return None;
            }
            let p = e.path();
            let is_dir = p.is_dir();
            let ok = is_dir || p.extension().and_then(|x| x.to_str()).is_some_and(|x| exts.contains(&x.to_ascii_lowercase().as_str()));
            ok.then_some((name, p, is_dir))
        })
        .collect();
    v.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    Ok(v)
}

fn reset_adjust(a: &Adjustment) -> Adjustment {
    use adjust::*;
    match a {
        Adjustment::BrightnessContrast(_) => Adjustment::BrightnessContrast(Default::default()),
        Adjustment::Exposure(_) => Adjustment::Exposure(Default::default()),
        Adjustment::Levels(_) => Adjustment::Levels(Default::default()),
        Adjustment::Curves(_) => Adjustment::Curves(Default::default()),
        Adjustment::HueSaturation(_) => Adjustment::HueSaturation(Default::default()),
        Adjustment::Vibrance(_) => Adjustment::Vibrance(Default::default()),
        Adjustment::ColorBalance(_) => Adjustment::ColorBalance(Default::default()),
        Adjustment::WhiteBalance(_) => Adjustment::WhiteBalance(Default::default()),
        Adjustment::ShadowsHighlights(_) => Adjustment::ShadowsHighlights(Default::default()),
        Adjustment::BlackWhite(_) => Adjustment::BlackWhite(BlackWhite::default()),
        Adjustment::Threshold(_) => Adjustment::Threshold(Default::default()),
        Adjustment::Posterize(_) => Adjustment::Posterize(Default::default()),
        Adjustment::Sepia(_) => Adjustment::Sepia(Default::default()),
        Adjustment::ChannelMixer(_) => Adjustment::ChannelMixer(Default::default()),
        Adjustment::GradientMap(_) => Adjustment::GradientMap(Default::default()),
        Adjustment::PhotoFilter(_) => Adjustment::PhotoFilter(Default::default()),
        other => other.clone(),
    }
}

fn reset_filter(f: &Filter) -> Filter {
    use filter::*;
    match f {
        Filter::GaussianBlur(_) => Filter::GaussianBlur(Default::default()),
        Filter::BoxBlur(_) => Filter::BoxBlur(Default::default()),
        Filter::MotionBlur(_) => Filter::MotionBlur(Default::default()),
        Filter::RadialZoomBlur(_) => Filter::RadialZoomBlur(Default::default()),
        Filter::UnsharpMask(_) => Filter::UnsharpMask(Default::default()),
        Filter::Sharpen(_) => Filter::Sharpen(Default::default()),
        Filter::Median(_) => Filter::Median(Default::default()),
        Filter::AddNoise(_) => Filter::AddNoise(Default::default()),
        Filter::Emboss(_) => Filter::Emboss(Default::default()),
        Filter::Pixelate(_) => Filter::Pixelate(Default::default()),
        Filter::Vignette(_) => Filter::Vignette(Default::default()),
        Filter::Clarity(_) => Filter::Clarity(Default::default()),
        Filter::Dehaze(_) => Filter::Dehaze(Default::default()),
        Filter::Glow(_) => Filter::Glow(Default::default()),
        other => other.clone(),
    }
}

/// "Save changes?" for tabs that are closing (one at a time).
pub fn closing_prompt(app: &mut App, ctx: &egui::Context) {
    let Some(&slot) = app.closing.first() else { return };
    let Some(i) = app.tabs.iter().position(|t| t.slot == slot) else {
        app.closing.remove(0);
        return;
    };
    if app.jobs.iter().any(|j| j.label.starts_with("Saving")) {
        return; // a save for it is running; wait
    }
    app.current = i;
    let title = app.tabs[i].title.clone();
    let touch = app.touch_mode;
    window("Save changes?").show(ctx, |ui| {
        ui.label(format!("“{title}” has changes that haven't been saved."));
        let size = vec2(130.0, if touch { 48.0 } else { 28.0 });
        ui.horizontal(|ui| {
            if ui.add(egui::Button::new(RichText::new("Save").strong()).min_size(size)).clicked() && !app.save(ctx, false) {
                app.cancel_window_close();
            }
            if ui.add(egui::Button::new("Don't save").min_size(size)).clicked() {
                app.drop_tab(slot);
            }
            if ui.add(egui::Button::new("Cancel").min_size(size)).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                app.cancel_window_close();
            }
        });
    });
}
