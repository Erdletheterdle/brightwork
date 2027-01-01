//! A brush stroke in progress, on a layer's pixels or on its mask.
//!
//! Masks are painted through a grey RGBA working copy (so the same brush engine works on them),
//! and each changed rectangle is copied back into the mask as the stroke goes.

use crate::app::Tab;
use brightwork_core::document::{crop_image, paste_image, Rect};
use brightwork_core::paint::Stroke;
use brightwork_core::retouch::RetouchStroke;
use brightwork_core::Document;
use image::{GrayImage, RgbaImage};
use std::sync::Arc;

pub enum Painter {
    Paint(Stroke),
    Retouch(RetouchStroke),
}

impl Painter {
    fn to(&mut self, img: &mut RgbaImage, x: f32, y: f32, pressure: f32) -> Rect {
        match self {
            Painter::Paint(s) => s.to(img, x, y, pressure),
            Painter::Retouch(s) => s.to(img, x, y, pressure),
        }
    }
    fn finish(&mut self, _img: &mut RgbaImage) -> Rect {
        match self {
            Painter::Paint(_) => Rect::default(),
            Painter::Retouch(s) => s.finish(_img),
        }
    }
    fn dirty(&self) -> Rect {
        match self {
            Painter::Paint(s) => s.dirty,
            Painter::Retouch(s) => s.dirty,
        }
    }
    fn before_patch(&self) -> RgbaImage {
        match self {
            Painter::Paint(s) => s.before_patch(),
            Painter::Retouch(s) => s.before_patch(),
        }
    }
}

struct MaskWork {
    work: RgbaImage,
    before: Document,
}

impl ActiveStroke {
    /// Spot-heal area marked so far (canvas rect), to show while dragging.
    pub fn marked(&self) -> Option<Rect> {
        match &self.painter {
            Painter::Retouch(s) if matches!(s.kind, brightwork_core::retouch::RetouchKind::SpotHeal) => Some(s.marked_area()),
            _ => None,
        }
    }
}

pub struct ActiveStroke {
    painter: Painter,
    pub layer_id: u64,
    pub label: &'static str,
    mask: Option<MaskWork>,
    /// Painting on a shape or text layer turns it into pixels: the whole document before, so
    /// undo and cancel bring the shapes or words back (a pixel patch alone wouldn't).
    editable_before: Option<Document>,
}

/// Grey working copy of a mask: white shows, black hides.
pub fn mask_to_rgba(m: &GrayImage) -> RgbaImage {
    RgbaImage::from_fn(m.width(), m.height(), |x, y| {
        let v = m.get_pixel(x, y).0[0];
        image::Rgba([v, v, v, 255])
    })
}

fn copy_back(work: &RgbaImage, mask: &mut GrayImage, r: Rect) {
    let w = work.width() as usize;
    for y in r.y as usize..(r.y + r.h) as usize {
        for x in r.x as usize..(r.x + r.w) as usize {
            mask.as_mut()[y * w + x] = work.as_raw()[(y * w + x) * 4];
        }
    }
}

impl ActiveStroke {
    /// Start on the active layer. `on_mask`: paint its mask (it must have one). `make` builds the
    /// painter from the pixels it will work on (kept as the stroke's "before").
    pub fn begin(tab: &mut Tab, on_mask: bool, label: &'static str, make: impl FnOnce(&Arc<RgbaImage>) -> Painter) -> Option<Self> {
        let layer = tab.doc.active_layer();
        let layer_id = layer.id;
        if on_mask {
            let mask = layer.mask.as_ref()?;
            let work = Arc::new(mask_to_rgba(mask));
            let painter = make(&work);
            Some(ActiveStroke { painter, layer_id, label, mask: Some(MaskWork { work: (*work).clone(), before: tab.doc.clone() }), editable_before: None })
        } else {
            let pixels = layer.pixels.clone();
            let editable_before = (layer.vector.is_some() || layer.text.is_some()).then(|| tab.doc.clone());
            let painter = make(&pixels);
            Some(ActiveStroke { painter, layer_id, label, mask: None, editable_before })
        }
    }

    pub fn to(&mut self, tab: &mut Tab, x: f32, y: f32, pressure: f32) {
        let Some(layer) = tab.doc.layers.iter_mut().find(|l| l.id == self.layer_id) else { return };
        let r = match &mut self.mask {
            Some(m) => {
                let r = self.painter.to(&mut m.work, x, y, pressure);
                if let Some(mask) = layer.mask.as_mut() {
                    copy_back(&m.work, Arc::make_mut(mask), r);
                }
                r
            }
            None => self.painter.to(layer.pixels_mut(), x, y, pressure),
        };
        // a layer style (shadow, glow) reaches beyond the painted pixels
        let reach = if layer.has_effects() { brightwork_core::effects::reach(&layer.effects) } else { 0 };
        let bounds = tab.doc.bounds();
        tab.display.invalidate(r.grow(reach).intersect(&bounds));
    }

    /// Pen up: let the painter finish (spot healing works here), then record undo.
    pub fn finish(mut self, tab: &mut Tab) {
        if let Some(layer) = tab.doc.layers.iter_mut().find(|l| l.id == self.layer_id) {
            let r = match &mut self.mask {
                Some(m) => {
                    let r = self.painter.finish(&mut m.work);
                    if let Some(mask) = layer.mask.as_mut() {
                        copy_back(&m.work, Arc::make_mut(mask), r);
                    }
                    r
                }
                None => self.painter.finish(layer.pixels_mut()),
            };
            tab.display.invalidate(r);
        }
        let dirty = self.painter.dirty();
        if dirty.is_empty() {
            return;
        }
        if let Some(b) = self.editable_before {
            tab.commit(self.label, b);
            return;
        }
        match self.mask {
            Some(m) => tab.history.record_state(self.label, m.before, &tab.doc),
            None => {
                let before = self.painter.before_patch();
                if let Some(l) = tab.doc.layers.iter().find(|l| l.id == self.layer_id) {
                    let after = crop_image(&l.pixels, dirty);
                    tab.history.record_pixels(self.label, self.layer_id, dirty, before, after);
                }
            }
        }
    }

    /// Abandon the stroke and put everything back.
    pub fn cancel(self, tab: &mut Tab) {
        let dirty = self.painter.dirty();
        if dirty.is_empty() {
            return;
        }
        if let Some(b) = self.editable_before {
            let active = tab.doc.active;
            tab.doc = b;
            tab.doc.active = active;
            tab.display.invalidate_all();
            return;
        }
        match self.mask {
            Some(m) => {
                let active = tab.doc.active;
                tab.doc = m.before;
                tab.doc.active = active;
            }
            None => {
                if let Some(l) = tab.doc.layers.iter_mut().find(|l| l.id == self.layer_id) {
                    paste_image(l.pixels_mut(), &self.painter.before_patch(), dirty.x, dirty.y);
                }
            }
        }
        tab.display.invalidate_all();
    }
}
