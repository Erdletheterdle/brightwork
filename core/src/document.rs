//! The document: a canvas size, a stack of layers (bottom first) and an optional selection.
//! Pixel buffers sit behind `Arc`, so snapshots for undo only copy what an edit actually touches.

use crate::blend::{composite_pixel, BlendMode};
use image::{GrayImage, Rgba, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Biggest canvas side we accept anywhere (open, new, resize, canvas size).
pub const MAX_SIDE: u32 = 30_000;
/// Biggest canvas area, in pixels (about 4 GB per layer would be absurd; this is ~1 GB).
pub const MAX_PIXELS: u64 = 250_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Rect { x, y, w, h }
    }
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
    pub fn right(&self) -> u32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> u32 {
        self.y + self.h
    }
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        Rect::new(x, y, self.right().max(o.right()) - x, self.bottom().max(o.bottom()) - y)
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        if r <= x || b <= y { Rect::default() } else { Rect::new(x, y, r - x, b - y) }
    }
    /// A float box (possibly off-canvas or negative) clipped to a canvas.
    pub fn from_f32_clipped(x0: f32, y0: f32, x1: f32, y1: f32, width: u32, height: u32) -> Rect {
        let cx0 = x0.min(x1).floor().max(0.0) as i64;
        let cy0 = y0.min(y1).floor().max(0.0) as i64;
        let cx1 = (x0.max(x1).ceil() as i64).min(width as i64);
        let cy1 = (y0.max(y1).ceil() as i64).min(height as i64);
        if cx1 <= cx0 || cy1 <= cy0 {
            return Rect::default();
        }
        Rect::new(cx0 as u32, cy0 as u32, (cx1 - cx0) as u32, (cy1 - cy0) as u32)
    }
}

/// Copy a rectangle out of an image.
pub fn crop_image(img: &RgbaImage, r: Rect) -> RgbaImage {
    image::imageops::crop_imm(img, r.x, r.y, r.w, r.h).to_image()
}

/// Paste `patch` into `img` at (x, y).
pub fn paste_image(img: &mut RgbaImage, patch: &RgbaImage, x: u32, y: u32) {
    let w = img.width() as usize;
    let pw = patch.width() as usize;
    for row in 0..patch.height() as usize {
        let dst = ((y as usize + row) * w + x as usize) * 4;
        let src = row * pw * 4;
        img.as_mut()[dst..dst + pw * 4].copy_from_slice(&patch.as_raw()[src..src + pw * 4]);
    }
}

static NEXT_LAYER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct Layer {
    /// Stable identity (for thumbnails and UI state); not saved.
    pub id: u64,
    pub name: String,
    pub pixels: Arc<RgbaImage>,
    /// Optional layer mask: white shows, black hides.
    pub mask: Option<Arc<GrayImage>>,
    pub mask_enabled: bool,
    pub opacity: f32,
    pub blend: BlendMode,
    pub visible: bool,
    pub locked: bool,
}

impl Layer {
    pub fn new(name: impl Into<String>, pixels: RgbaImage) -> Self {
        Layer {
            id: NEXT_LAYER_ID.fetch_add(1, Ordering::Relaxed),
            name: name.into(),
            pixels: Arc::new(pixels),
            mask: None,
            mask_enabled: true,
            opacity: 1.0,
            blend: BlendMode::Normal,
            visible: true,
            locked: false,
        }
    }

    pub fn filled(name: impl Into<String>, w: u32, h: u32, color: [u8; 4]) -> Self {
        Layer::new(name, RgbaImage::from_pixel(w, h, Rgba(color)))
    }

    /// The same layer with a new identity (for Duplicate).
    pub fn duplicate(&self) -> Self {
        Layer { id: NEXT_LAYER_ID.fetch_add(1, Ordering::Relaxed), name: format!("{} copy", self.name), ..self.clone() }
    }

    /// Writable pixels; copies them first if an undo snapshot still shares them.
    pub fn pixels_mut(&mut self) -> &mut RgbaImage {
        Arc::make_mut(&mut self.pixels)
    }

    pub fn width(&self) -> u32 {
        self.pixels.width()
    }
    pub fn height(&self) -> u32 {
        self.pixels.height()
    }
}

#[derive(Clone, Debug)]
pub struct Document {
    pub width: u32,
    pub height: u32,
    /// Bottom layer first.
    pub layers: Vec<Layer>,
    pub active: usize,
    /// Canvas-size selection strength; `None` means nothing is selected (tools act everywhere).
    pub selection: Option<Arc<GrayImage>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DocError {
    TooBig { width: u32, height: u32 },
    Empty,
    BadLayer,
}

impl std::fmt::Display for DocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DocError::TooBig { width, height } => write!(
                f,
                "{width} × {height} is too big. The largest allowed is {MAX_SIDE} pixels a side and {} megapixels.",
                MAX_PIXELS / 1_000_000
            ),
            DocError::Empty => write!(f, "The image would have no pixels."),
            DocError::BadLayer => write!(f, "That layer doesn't exist."),
        }
    }
}

impl std::error::Error for DocError {}

pub fn check_size(width: u32, height: u32) -> Result<(), DocError> {
    if width == 0 || height == 0 {
        return Err(DocError::Empty);
    }
    if width > MAX_SIDE || height > MAX_SIDE || width as u64 * height as u64 > MAX_PIXELS {
        return Err(DocError::TooBig { width, height });
    }
    Ok(())
}

impl Document {
    /// A new document with one filled background layer.
    pub fn new(width: u32, height: u32, background: [u8; 4]) -> Result<Self, DocError> {
        check_size(width, height)?;
        Ok(Document { width, height, layers: vec![Layer::filled("Background", width, height, background)], active: 0, selection: None })
    }

    pub fn from_image(img: RgbaImage, name: &str) -> Result<Self, DocError> {
        check_size(img.width(), img.height())?;
        let (width, height) = img.dimensions();
        Ok(Document { width, height, layers: vec![Layer::new(name, img)], active: 0, selection: None })
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    pub fn active_layer(&self) -> &Layer {
        &self.layers[self.active.min(self.layers.len() - 1)]
    }

    pub fn active_layer_mut(&mut self) -> &mut Layer {
        let i = self.active.min(self.layers.len() - 1);
        &mut self.layers[i]
    }

    pub fn selection_mask(&self) -> Option<&GrayImage> {
        self.selection.as_deref()
    }

    /// Composite every visible layer into a new image.
    pub fn composite(&self) -> RgbaImage {
        let mut out = RgbaImage::new(self.width, self.height);
        self.composite_into(&mut out, self.bounds());
        out
    }

    /// Re-composite one rectangle of the canvas into `out` (canvas-sized).
    pub fn composite_into(&self, out: &mut RgbaImage, rect: Rect) {
        let rect = rect.intersect(&self.bounds());
        if rect.is_empty() {
            return;
        }
        let w = self.width as usize;
        let layers: Vec<&Layer> = self.layers.iter().filter(|l| l.visible && l.opacity > 0.0).collect();
        out.as_mut()
            .par_chunks_mut(w * 4)
            .enumerate()
            .skip(rect.y as usize)
            .take(rect.h as usize)
            .for_each(|(y, row)| {
                for x in rect.x as usize..rect.right() as usize {
                    let mut px = [0u8; 4];
                    for layer in &layers {
                        let i = (y * w + x) * 4;
                        let src = &layer.pixels.as_raw()[i..i + 4];
                        if src[3] == 0 {
                            continue;
                        }
                        let mut opacity = layer.opacity;
                        if let (Some(mask), true) = (&layer.mask, layer.mask_enabled) {
                            opacity *= mask.as_raw()[y * w + x] as f32 / 255.0;
                        }
                        px = composite_pixel(px, [src[0], src[1], src[2], src[3]], opacity, layer.blend);
                    }
                    row[x * 4..x * 4 + 4].copy_from_slice(&px);
                }
            });
    }

    pub fn add_layer(&mut self, layer: Layer) {
        let at = (self.active + 1).min(self.layers.len());
        self.layers.insert(at, layer);
        self.active = at;
    }

    pub fn new_empty_layer(&mut self) {
        let n = self.layers.len() + 1;
        self.add_layer(Layer::filled(format!("Layer {n}"), self.width, self.height, [0, 0, 0, 0]));
    }

    pub fn duplicate_layer(&mut self) {
        let copy = self.active_layer().duplicate();
        self.add_layer(copy);
    }

    /// Delete the active layer; the last layer can't be deleted.
    pub fn delete_layer(&mut self) -> bool {
        if self.layers.len() <= 1 {
            return false;
        }
        self.layers.remove(self.active);
        self.active = self.active.saturating_sub(1).min(self.layers.len() - 1);
        true
    }

    /// Move the active layer up (towards the top) or down.
    pub fn move_layer(&mut self, up: bool) -> bool {
        let i = self.active;
        let j = if up { i + 1 } else { i.wrapping_sub(1) };
        if j >= self.layers.len() {
            return false;
        }
        self.layers.swap(i, j);
        self.active = j;
        true
    }

    /// Merge the active layer into the one below it.
    pub fn merge_down(&mut self) -> bool {
        let i = self.active;
        if i == 0 || i >= self.layers.len() {
            return false;
        }
        let top = self.layers[i].clone();
        let below = &mut self.layers[i - 1];
        if top.visible {
            let mask = top.mask.clone().filter(|_| top.mask_enabled);
            let dst = below.pixels_mut();
            let w = dst.width() as usize;
            dst.as_mut().par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                for x in 0..w {
                    let i = (y * w + x) * 4;
                    let s = &top.pixels.as_raw()[i..i + 4];
                    let mut o = top.opacity;
                    if let Some(m) = &mask {
                        o *= m.as_raw()[y * w + x] as f32 / 255.0;
                    }
                    let b = [row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]];
                    row[x * 4..x * 4 + 4].copy_from_slice(&composite_pixel(b, [s[0], s[1], s[2], s[3]], o, top.blend));
                }
            });
        }
        self.layers.remove(i);
        self.active = i - 1;
        true
    }

    /// Replace all layers with one holding the composite.
    pub fn flatten(&mut self) {
        let img = self.composite();
        self.layers = vec![Layer::new("Background", img)];
        self.active = 0;
    }

    /// Does any visible pixel have transparency? (Decides whether JPEG export needs a background.)
    pub fn has_transparency(&self) -> bool {
        self.composite().pixels().any(|p| p.0[3] < 255)
    }

    /// Bytes held by the pixel buffers (for memory display and undo budgeting).
    pub fn byte_size(&self) -> usize {
        self.layers.iter().map(|l| l.pixels.as_raw().len() + l.mask.as_ref().map_or(0, |m| m.as_raw().len())).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_ops() {
        let a = Rect::new(0, 0, 10, 10);
        let b = Rect::new(5, 5, 10, 10);
        assert_eq!(a.intersect(&b), Rect::new(5, 5, 5, 5));
        assert_eq!(a.union(&b), Rect::new(0, 0, 15, 15));
        assert!(a.intersect(&Rect::new(20, 20, 1, 1)).is_empty());
        assert_eq!(Rect::from_f32_clipped(-5.0, -5.0, 3.2, 2.5, 10, 10), Rect::new(0, 0, 4, 3));
    }

    #[test]
    fn composite_respects_visibility_opacity_and_mask() {
        let mut doc = Document::new(2, 1, [0, 0, 0, 255]).unwrap();
        doc.add_layer(Layer::filled("white", 2, 1, [255, 255, 255, 255]));
        assert_eq!(doc.composite().get_pixel(0, 0).0, [255, 255, 255, 255]);
        doc.layers[1].opacity = 0.5;
        assert_eq!(doc.composite().get_pixel(0, 0).0, [128, 128, 128, 255]);
        doc.layers[1].opacity = 1.0;
        doc.layers[1].mask = Some(Arc::new(GrayImage::from_raw(2, 1, vec![255, 0]).unwrap()));
        let c = doc.composite();
        assert_eq!(c.get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert_eq!(c.get_pixel(1, 0).0, [0, 0, 0, 255]);
        doc.layers[1].visible = false;
        assert_eq!(doc.composite().get_pixel(0, 0).0, [0, 0, 0, 255]);
    }

    #[test]
    fn layer_stack_operations() {
        let mut doc = Document::new(4, 4, [255, 0, 0, 255]).unwrap();
        doc.new_empty_layer();
        assert_eq!((doc.layers.len(), doc.active), (2, 1));
        assert!(!doc.move_layer(true));
        assert!(doc.move_layer(false));
        assert_eq!(doc.layers[1].name, "Background");
        doc.active = 1;
        assert!(doc.merge_down());
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(doc.composite().get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert!(!doc.delete_layer());
    }

    #[test]
    fn snapshots_share_pixels_until_written() {
        let mut doc = Document::new(8, 8, [1, 2, 3, 255]).unwrap();
        let snap = doc.clone();
        assert!(Arc::ptr_eq(&snap.layers[0].pixels, &doc.layers[0].pixels));
        doc.layers[0].pixels_mut().put_pixel(0, 0, Rgba([9, 9, 9, 9]));
        assert_eq!(snap.layers[0].pixels.get_pixel(0, 0).0, [1, 2, 3, 255]);
    }

    #[test]
    fn size_limits() {
        assert!(Document::new(0, 10, [0; 4]).is_err());
        assert!(Document::new(MAX_SIDE + 1, 10, [0; 4]).is_err());
        assert!(Document::new(20_000, 20_000, [0; 4]).is_err());
    }
}
