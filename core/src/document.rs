//! The document: a canvas size, a stack of layers (bottom first) and an optional selection.
//! Pixel buffers sit behind `Arc`, so snapshots for undo only copy what an edit actually touches.

use crate::adjust::Adjustment;
use crate::effects::EffectEntry;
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
    /// Grown by `n` on every side (not clipped; may start at 0).
    pub fn grow(&self, n: u32) -> Rect {
        let x = self.x.saturating_sub(n);
        let y = self.y.saturating_sub(n);
        Rect { x, y, w: self.x + self.w + n - x, h: self.y + self.h + n - y }
    }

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

/// Can this adjustment be an adjustment layer? (It must work pixel by pixel, since layers are composited a row at a time.)
pub fn can_be_layer(a: &Adjustment) -> bool {
    a.is_per_pixel()
}

static NEXT_LAYER_ID: AtomicU64 = AtomicU64::new(1);

/// Where a dragged layer lands, relative to the row it's dropped on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropPlace {
    Above,
    Below,
    /// Into a group, as its top layer.
    Into,
}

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
    /// An adjustment layer changes the colours of everything below it instead of holding pixels
    /// (its `pixels` is then a 1×1 placeholder). Only per-pixel adjustments are allowed.
    pub adjustment: Option<Adjustment>,
    /// Clipping mask: only shows where the nearest unclipped layer below has pixels.
    pub clip: bool,
    /// Layer styles (shadow, glow, outline…), drawn live around the layer's pixels.
    pub effects: Vec<EffectEntry>,
    /// Vector shapes: the layer's pixels are drawn from these, so they stay sharp and editable.
    /// Painting on the pixels directly turns the layer into an ordinary one.
    pub vector: Option<crate::vector::VectorLayer>,
    /// Editable text: the layer's pixels are drawn from this. Painting turns it into an ordinary layer.
    pub text: Option<crate::text::TextLayer>,
    /// A group (folder) header: holds no pixels; its layers sit directly below it in the list.
    /// Hiding it or lowering its opacity applies to everything inside.
    pub is_group: bool,
    /// Group folded shut in the Layers panel (display only).
    pub collapsed: bool,
    /// The group this layer is in (the group header's id).
    pub parent: Option<u64>,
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
            adjustment: None,
            clip: false,
            effects: vec![],
            vector: None,
            text: None,
            is_group: false,
            collapsed: false,
            parent: None,
        }
    }

    /// An empty group header.
    pub fn group(name: impl Into<String>) -> Self {
        let mut l = Layer::new(name, RgbaImage::new(1, 1));
        l.is_group = true;
        l
    }

    /// Turn editable text into vector shapes, on the same layer (its group, lock, mask and style stay).
    pub fn text_to_shapes(&mut self) -> bool {
        let Some(t) = self.text.take() else { return false };
        self.vector = Some(crate::vector::VectorLayer { shapes: vec![t.to_shape()] });
        self.render_vector();
        true
    }

    /// Adjustment layers and group headers have no pixels of their own.
    pub fn no_pixels(&self) -> bool {
        self.adjustment.is_some() || self.is_group
    }

    /// An editable text layer of the given canvas size.
    pub fn text(name: impl Into<String>, t: crate::text::TextLayer, w: u32, h: u32) -> Self {
        let mut l = Layer::new(name, t.render(w, h));
        l.text = Some(t);
        l
    }

    /// Redraw a text layer's pixels from its settings.
    pub fn render_text(&mut self) {
        if let Some(t) = &self.text {
            let (w, h) = (self.pixels.width(), self.pixels.height());
            self.pixels = Arc::new(t.render(w, h));
        }
    }

    /// Move (and evenly scale, by `scale`) a text layer so point p goes to f(p), redrawn at `w`×`h`.
    /// Text can't be stretched or turned and stay text: pass `scale: None` for those, and the layer
    /// becomes ordinary pixels (returns false so the caller transforms the pixels).
    pub fn map_text(&mut self, f: impl Fn((f32, f32)) -> (f32, f32), scale: Option<f32>, w: u32, h: u32) -> bool {
        let Some(t) = &mut self.text else { return false };
        let Some(k) = scale else {
            self.text = None;
            return false;
        };
        (t.x, t.y) = f((t.x, t.y));
        t.style.size *= k;
        t.style.letter_spacing *= k;
        self.pixels = Arc::new(t.render(w, h));
        true
    }

    /// A vector layer of the given canvas size, drawn from `shapes`.
    pub fn vector(name: impl Into<String>, shapes: crate::vector::VectorLayer, w: u32, h: u32) -> Self {
        let mut l = Layer::new(name, crate::vector::render(&shapes, w, h));
        l.vector = Some(shapes);
        l
    }

    /// Redraw a vector layer's pixels from its shapes (at the current pixel size).
    pub fn render_vector(&mut self) {
        if let Some(v) = &self.vector {
            let (w, h) = (self.pixels.width(), self.pixels.height());
            self.pixels = Arc::new(crate::vector::render(v, w, h));
        }
    }

    /// Move/scale/rotate a vector layer's shapes with `f`, scaling stroke widths by `stroke_scale`,
    /// and redraw it at `w`×`h`. Returns false for ordinary layers.
    pub fn map_vector(&mut self, f: impl Fn((f32, f32)) -> (f32, f32), stroke_scale: f32, w: u32, h: u32) -> bool {
        let Some(v) = &mut self.vector else { return false };
        for sh in &mut v.shapes {
            sh.transform(&f);
            if let Some(st) = &mut sh.stroke {
                st.width *= stroke_scale;
            }
        }
        self.pixels = Arc::new(crate::vector::render(v, w, h));
        true
    }

    pub fn has_effects(&self) -> bool {
        !self.is_adjustment() && self.effects.iter().any(|e| e.enabled)
    }

    /// The layer's pixels with its styles drawn, over `area` grown by how far the styles reach
    /// (so the part inside `area` is exact). Returns the image and where it sits on the canvas.
    pub fn styled(&self, area: Rect) -> (RgbaImage, Rect) {
        let reach = crate::effects::reach(&self.effects);
        let (w, h) = (self.pixels.width(), self.pixels.height());
        let grown = area.grow(reach).intersect(&Rect::new(0, 0, w, h));
        let piece = crop_image(&self.pixels, grown);
        (crate::effects::render(&piece, &self.effects), grown)
    }

    /// The layer's pixels as shown: with styles, if it has any.
    pub fn shown_pixels(&self) -> Arc<RgbaImage> {
        if self.has_effects() {
            let (w, h) = (self.pixels.width(), self.pixels.height());
            Arc::new(self.styled(Rect::new(0, 0, w, h)).0)
        } else {
            self.pixels.clone()
        }
    }

    /// An adjustment layer (`adj` must be per-pixel).
    pub fn adjustment(name: impl Into<String>, adj: Adjustment) -> Self {
        let mut l = Layer::new(name, RgbaImage::new(1, 1));
        l.adjustment = Some(adj);
        l
    }

    pub fn is_adjustment(&self) -> bool {
        self.adjustment.is_some()
    }

    pub fn filled(name: impl Into<String>, w: u32, h: u32, color: [u8; 4]) -> Self {
        Layer::new(name, RgbaImage::from_pixel(w, h, Rgba(color)))
    }

    /// The same layer with a new identity (for Duplicate).
    pub fn duplicate(&self) -> Self {
        Layer { id: NEXT_LAYER_ID.fetch_add(1, Ordering::Relaxed), name: format!("{} copy", self.name), ..self.clone() }
    }

    /// Writable pixels; copies them first if an undo snapshot still shares them.
    /// Pixels to paint on. A vector layer stops being one: its shapes are dropped and the pixels kept.
    pub fn pixels_mut(&mut self) -> &mut RgbaImage {
        self.vector = None;
        self.text = None;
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
    /// Guide lines for lining things up (they don't print).
    pub guides: Vec<Guide>,
    /// Layers picked together in the Layers panel (ids). Only counts while it includes the
    /// active layer, so anything that moves the active layer elsewhere quietly ends it.
    pub picked: Vec<u64>,
}

/// A guide line: `vertical` ones sit at x = `at`, the others at y = `at` (canvas pixels).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Guide {
    pub vertical: bool,
    pub at: f32,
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
        Ok(Document { width, height, layers: vec![Layer::filled("Background", width, height, background)], active: 0, selection: None, guides: vec![], picked: vec![] })
    }

    pub fn from_image(img: RgbaImage, name: &str) -> Result<Self, DocError> {
        check_size(img.width(), img.height())?;
        let (width, height) = img.dimensions();
        Ok(Document { width, height, layers: vec![Layer::new(name, img)], active: 0, selection: None, guides: vec![], picked: vec![] })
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
    ///
    /// Layers are applied bottom to top, a row at a time. Adjustment layers recolour what has been
    /// composited so far; clipped layers are limited to the coverage of their base layer.
    pub fn composite_into(&self, out: &mut RgbaImage, rect: Rect) {
        let rect = rect.intersect(&self.bounds());
        if rect.is_empty() {
            return;
        }
        let w = self.width as usize;
        let (x0, rw) = (rect.x as usize, rect.w as usize);
        // a clipped layer's base is the nearest unclipped layer below it; if the base is hidden, the clipped layers are too
        let mut base_visible = true;
        let mut layers: Vec<(&Layer, bool, f32)> = vec![];
        for (i, l) in self.layers.iter().enumerate() {
            if l.is_group {
                continue;
            }
            // groups pass their visibility and opacity down to what's inside
            let (shown, opacity) = self.effective(i);
            if !l.clip {
                base_visible = shown && opacity > 0.0;
            }
            if shown && opacity > 0.0 && (!l.clip || base_visible) {
                layers.push((l, l.clip, opacity));
            }
        }
        // layers with styles: render them for this area first (styles reach outside the pixels)
        let styled: Vec<Option<(RgbaImage, Rect)>> = layers.iter().map(|(l, _, _)| l.has_effects().then(|| l.styled(rect))).collect();
        out.as_mut()
            .par_chunks_mut(w * 4)
            .enumerate()
            .skip(rect.y as usize)
            .take(rect.h as usize)
            .for_each(|(y, row)| {
                let mut acc = vec![0u8; rw * 4];
                // coverage of the current clipping base at each pixel (0..1)
                let mut base = vec![1.0f32; rw];
                let mut seg = RgbaImage::new(rw as u32, 1);
                for (li, (layer, clipped, opacity)) in layers.iter().enumerate() {
                    let mask = layer.mask.as_ref().filter(|_| layer.mask_enabled).map(|m| &m.as_raw()[y * w..(y + 1) * w]);
                    let weight = |x: usize, base: &[f32]| {
                        let mut o = *opacity;
                        if let Some(m) = mask {
                            o *= m[x0 + x] as f32 / 255.0;
                        }
                        if *clipped {
                            o *= base[x];
                        }
                        o
                    };
                    if let Some(adj) = &layer.adjustment {
                        seg.as_mut().copy_from_slice(&acc);
                        adj.apply(&mut seg, None);
                        let adjusted = seg.as_raw();
                        for x in 0..rw {
                            let o = weight(x, &base);
                            let b = [acc[x * 4], acc[x * 4 + 1], acc[x * 4 + 2], acc[x * 4 + 3]];
                            if o <= 0.0 || b[3] == 0 {
                                continue;
                            }
                            let s = [adjusted[x * 4], adjusted[x * 4 + 1], adjusted[x * 4 + 2], b[3]];
                            acc[x * 4..x * 4 + 4].copy_from_slice(&composite_pixel(b, s, o, layer.blend));
                        }
                        if !*clipped {
                            base.iter_mut().for_each(|v| *v = 1.0);
                        }
                        continue;
                    }
                    let px = match &styled[li] {
                        Some((img, at)) => {
                            let iw = at.w as usize;
                            let start = ((y - at.y as usize) * iw + (x0 - at.x as usize)) * 4;
                            &img.as_raw()[start..start + rw * 4]
                        }
                        None => &layer.pixels.as_raw()[(y * w + x0) * 4..(y * w + x0 + rw) * 4],
                    };
                    for x in 0..rw {
                        let src = &px[x * 4..x * 4 + 4];
                        let o = weight(x, &base);
                        if !*clipped {
                            // this layer becomes the base for clipped layers above it
                            base[x] = src[3] as f32 / 255.0 * o.min(1.0);
                        }
                        if src[3] == 0 || o <= 0.0 {
                            continue;
                        }
                        let b = [acc[x * 4], acc[x * 4 + 1], acc[x * 4 + 2], acc[x * 4 + 3]];
                        acc[x * 4..x * 4 + 4].copy_from_slice(&composite_pixel(b, [src[0], src[1], src[2], src[3]], o, layer.blend));
                    }
                }
                row[x0 * 4..(x0 + rw) * 4].copy_from_slice(&acc);
            });
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.layers.iter().position(|l| l.id == id)
    }

    /// Is layer `i` inside group `gid` (at any depth)?
    pub fn is_inside(&self, i: usize, gid: u64) -> bool {
        let mut p = self.layers[i].parent;
        let mut guard = 0;
        while let Some(id) = p {
            if id == gid {
                return true;
            }
            p = self.index_of(id).and_then(|j| self.layers[j].parent);
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        false
    }

    /// How deep layer `i` is nested (0 = top level).
    pub fn depth(&self, i: usize) -> usize {
        let mut d = 0;
        let mut p = self.layers[i].parent;
        while let Some(id) = p {
            d += 1;
            p = self.index_of(id).and_then(|j| self.layers[j].parent);
            if d > 64 {
                break;
            }
        }
        d
    }

    /// Locked itself, or inside a locked group.
    pub fn locked_at(&self, i: usize) -> bool {
        let mut p = Some(self.layers[i].id);
        let mut guard = 0;
        while let Some(id) = p {
            let Some(j) = self.index_of(id) else { break };
            if self.layers[j].locked {
                return true;
            }
            p = self.layers[j].parent;
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        false
    }

    /// Can't move or change layer `i` as a whole: it, a group around it, or (for a group) any layer inside is locked.
    pub fn block_locked(&self, i: usize) -> bool {
        self.locked_at(i) || self.block(i).any(|j| self.layers[j].locked)
    }

    /// Every layer's group exists, is a group, and the layer sits inside that group's block
    /// (directly below the header, among its other layers). All group operations rely on this.
    pub fn groups_ok(&self) -> Result<(), String> {
        for (i, l) in self.layers.iter().enumerate() {
            let Some(pid) = l.parent else { continue };
            let Some(g) = self.index_of(pid) else { return Err(format!("layer {i} ({}) is in a group that doesn't exist", l.name)) };
            if !self.layers[g].is_group {
                return Err(format!("layer {i} ({}) is inside layer {g}, which isn't a group", l.name));
            }
            if i >= g || !self.block(g).contains(&i) {
                return Err(format!("layer {i} ({}) is outside its group {g}", l.name));
            }
            if pid == l.id {
                return Err(format!("layer {i} is its own group"));
            }
        }
        // and nothing sits inside a group's block without belonging to it
        for (g, l) in self.layers.iter().enumerate() {
            if l.is_group {
                for i in self.block(g) {
                    if i != g && !self.is_inside(i, l.id) {
                        return Err(format!("layer {i} sits in group {g}'s place without being in it"));
                    }
                }
            }
        }
        Ok(())
    }

    /// Shown at all, and the opacity after every enclosing group's opacity.
    pub fn effective(&self, i: usize) -> (bool, f32) {
        let l = &self.layers[i];
        let (mut shown, mut o) = (l.visible, l.opacity);
        let mut p = l.parent;
        let mut guard = 0;
        while let Some(id) = p {
            let Some(j) = self.index_of(id) else { break };
            shown &= self.layers[j].visible;
            o *= self.layers[j].opacity;
            p = self.layers[j].parent;
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        (shown, o)
    }

    /// The layers a layer stands for: itself, plus everything inside if it's a group (they sit directly below it).
    pub fn block(&self, i: usize) -> std::ops::RangeInclusive<usize> {
        let l = &self.layers[i];
        if !l.is_group {
            return i..=i;
        }
        let mut start = i;
        while start > 0 && self.is_inside(start - 1, l.id) {
            start -= 1;
        }
        start..=i
    }

    /// Is layer `i` hidden in the Layers panel because a group around it is collapsed?
    pub fn folded_away(&self, i: usize) -> bool {
        let mut p = self.layers[i].parent;
        let mut guard = 0;
        while let Some(id) = p {
            let Some(j) = self.index_of(id) else { break };
            if self.layers[j].collapsed {
                return true;
            }
            p = self.layers[j].parent;
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        false
    }

    /// Move the layers in `block` so the block starts at `to` (an index in the list without the block).
    fn move_block(&mut self, block: std::ops::RangeInclusive<usize>, to: usize) {
        let items: Vec<Layer> = self.layers.drain(block.clone()).collect();
        let n = items.len();
        let to = to.min(self.layers.len());
        for (k, l) in items.into_iter().enumerate() {
            self.layers.insert(to + k, l);
        }
        self.active = to + n - 1;
    }

    pub fn add_layer(&mut self, mut layer: Layer) {
        let at = (self.active + 1).min(self.layers.len());
        // new layers join the active layer's group (or go into the active group, if it's open)
        if let Some(a) = self.layers.get(self.active) {
            layer.parent = if a.is_group && !a.collapsed && !layer.is_group { Some(a.id) } else { a.parent };
            if a.is_group && !a.collapsed && !layer.is_group {
                // just below the header, as the group's top layer
                self.layers.insert(self.active, layer);
                return;
            }
        }
        self.layers.insert(at, layer);
        self.active = at;
    }

    /// Drag and drop in the Layers panel: move layer `src` (a group with everything inside)
    /// just above or below layer `target`, or into group `target` as its top layer.
    pub fn move_to(&mut self, src: usize, target: usize, place: DropPlace) -> bool {
        if src >= self.layers.len() || target >= self.layers.len() {
            return false;
        }
        let sb = self.block(src);
        if sb.contains(&target) {
            return false; // onto itself, or into itself
        }
        let (src_id, tid) = (self.layers[src].id, self.layers[target].id);
        let parent = match place {
            DropPlace::Into if self.layers[target].is_group => Some(tid),
            DropPlace::Into => return false,
            _ => self.layers[target].parent,
        };
        let items: Vec<Layer> = self.layers.drain(sb).collect();
        let t = self.index_of(tid).expect("target is outside the moved block");
        let at = match place {
            DropPlace::Above => t + 1,
            DropPlace::Below => *self.block(t).start(),
            DropPlace::Into => t,
        };
        for (k, l) in items.into_iter().enumerate() {
            self.layers.insert(at + k, l);
        }
        let i = self.index_of(src_id).expect("moved layer");
        self.layers[i].parent = parent;
        self.active = i;
        true
    }

    /// The layers picked together, as indices from the bottom, leaving out anything inside a picked
    /// group (it goes along with the group). Just the active layer when there's no multi-pick.
    pub fn picks(&self) -> Vec<usize> {
        let a = self.layers[self.active].id;
        if self.picked.len() < 2 || !self.picked.contains(&a) {
            return vec![self.active];
        }
        let mut out: Vec<usize> = self.picked.iter().filter_map(|&id| self.index_of(id)).collect();
        out.sort_unstable();
        out.dedup();
        let groups: Vec<u64> = out.iter().filter(|&&i| self.layers[i].is_group).map(|&i| self.layers[i].id).collect();
        out.retain(|&i| !groups.iter().any(|&g| g != self.layers[i].id && self.is_inside(i, g)));
        out
    }

    /// Forget a multi-pick that no longer counts (the active layer moved elsewhere), so it can't
    /// quietly come back later when the active layer happens to return to one of them.
    pub fn tidy_picks(&mut self) {
        if self.picks().len() < 2 {
            self.picked.clear();
        }
    }

    /// Is layer `i` one of several picked layers (or the active one)?
    pub fn is_picked(&self, i: usize) -> bool {
        i == self.active || (self.picked.contains(&self.layers[self.active].id) && self.picked.contains(&self.layers[i].id))
    }

    /// Pick just one layer.
    pub fn pick_only(&mut self, i: usize) {
        self.active = i.min(self.layers.len() - 1);
        self.picked.clear();
    }

    /// Ctrl-click: add layer `i` to the picked layers (it becomes the active one), or take it out.
    pub fn toggle_pick(&mut self, i: usize) {
        if i >= self.layers.len() {
            return;
        }
        let a = self.layers[self.active].id;
        if !self.picked.contains(&a) {
            self.picked = vec![a];
        }
        let id = self.layers[i].id;
        if let Some(k) = self.picked.iter().position(|&p| p == id) {
            if self.picked.len() == 1 {
                return; // always keep one layer picked
            }
            self.picked.remove(k);
            if i == self.active {
                let next = *self.picked.last().expect("one left");
                self.active = self.index_of(next).unwrap_or(0);
            }
        } else {
            self.picked.push(id);
            self.active = i;
        }
        if self.picked.len() < 2 {
            self.picked.clear();
        }
    }

    /// Shift-click: pick every layer from the active one to layer `i` (skipping ones folded away).
    pub fn pick_range(&mut self, i: usize) {
        if i >= self.layers.len() {
            return;
        }
        let (lo, hi) = (i.min(self.active), i.max(self.active));
        self.picked = (lo..=hi).filter(|&k| k == i || k == self.active || !self.folded_away(k)).map(|k| self.layers[k].id).collect();
        self.active = i;
        if self.picked.len() < 2 {
            self.picked.clear();
        }
    }

    /// Put the picked layers into a new group, in their order, where the topmost of them was.
    pub fn group_picked(&mut self) {
        let picks = self.picks();
        if picks.len() < 2 {
            self.group_active();
            return;
        }
        let ids: Vec<u64> = picks.iter().map(|&i| self.layers[i].id).collect();
        let top = *picks.last().expect("two picks");
        let mut g = Layer::group(format!("Group {}", self.layers.iter().filter(|l| l.is_group).count() + 1));
        g.parent = self.layers[top].parent;
        let gid = g.id;
        self.layers.insert(top + 1, g);
        // bottom one first: each next one lands above the last, keeping their order
        for id in ids {
            let (Some(i), Some(h)) = (self.index_of(id), self.index_of(gid)) else { continue };
            self.move_to(i, h, DropPlace::Into);
        }
        self.active = self.index_of(gid).expect("new group");
        self.picked.clear();
    }

    /// Delete every picked layer. Refuses (changing nothing) if only groups would be left.
    pub fn delete_picked(&mut self) -> bool {
        let picks = self.picks();
        if picks.len() < 2 {
            return self.delete_layer();
        }
        let gone: std::collections::HashSet<usize> = picks.iter().flat_map(|&i| self.block(i)).collect();
        if (0..self.layers.len()).all(|i| gone.contains(&i) || self.layers[i].is_group) {
            return false;
        }
        let low = *picks.first().expect("picks");
        let mut k = 0;
        self.layers.retain(|_| {
            k += 1;
            !gone.contains(&(k - 1))
        });
        self.picked.clear();
        self.active = low.saturating_sub(1).min(self.layers.len() - 1);
        true
    }

    /// Drag and drop several picked layers at once; they keep their order.
    pub fn move_picked_to(&mut self, target: usize, place: DropPlace) -> bool {
        let picks = self.picks();
        if picks.len() < 2 {
            return self.move_to(self.active, target, place);
        }
        if picks.iter().any(|&p| self.block(p).contains(&target)) || target >= self.layers.len() {
            return false;
        }
        let ids: Vec<u64> = picks.iter().map(|&i| self.layers[i].id).collect();
        let mut anchor = self.layers[target].id;
        let mut place = place;
        // top one first, each next one going just below the one before
        for &id in ids.iter().rev() {
            let (Some(i), Some(t)) = (self.index_of(id), self.index_of(anchor)) else { return false };
            if !self.move_to(i, t, place) {
                return false;
            }
            anchor = id;
            place = DropPlace::Below;
        }
        self.picked = ids;
        self.active = self.index_of(anchor).expect("moved");
        let top = *self.picked.last().expect("ids");
        self.active = self.index_of(top).unwrap_or(self.active);
        true
    }

    /// Put the active layer (or group) into a new group.
    pub fn group_active(&mut self) {
        let b = self.block(self.active);
        let mut g = Layer::group(format!("Group {}", self.layers.iter().filter(|l| l.is_group).count() + 1));
        g.parent = self.layers[*b.end()].parent;
        let gid = g.id;
        self.layers[*b.end()].parent = Some(gid);
        self.layers.insert(*b.end() + 1, g);
        self.active = *b.end() + 1;
    }

    /// A new empty group above the active layer.
    pub fn new_group(&mut self) {
        let b = self.block(self.active);
        let mut g = Layer::group(format!("Group {}", self.layers.iter().filter(|l| l.is_group).count() + 1));
        g.parent = self.layers[*b.end()].parent;
        self.layers.insert(*b.end() + 1, g);
        self.active = *b.end() + 1;
    }

    /// Dissolve the active group: its layers stay where they are, one level up.
    pub fn ungroup(&mut self) -> bool {
        let i = self.active;
        if !self.layers[i].is_group {
            return false;
        }
        let (gid, up) = (self.layers[i].id, self.layers[i].parent);
        for l in &mut self.layers {
            if l.parent == Some(gid) {
                l.parent = up;
            }
        }
        self.layers.remove(i);
        self.active = i.saturating_sub(1).min(self.layers.len() - 1);
        true
    }

    pub fn new_empty_layer(&mut self) {
        let n = self.layers.len() + 1;
        self.add_layer(Layer::filled(format!("Layer {n}"), self.width, self.height, [0, 0, 0, 0]));
    }

    pub fn duplicate_layer(&mut self) {
        let b = self.block(self.active);
        if b.start() == b.end() {
            let copy = self.active_layer().duplicate();
            let at = self.active + 1;
            self.layers.insert(at, copy);
            self.active = at;
            return;
        }
        // a group: copy it and everything inside, with new identities, above the original
        let mut map = std::collections::HashMap::new();
        let mut copies: Vec<Layer> = self.layers[b.clone()].iter().map(|l| {
            let c = Layer { id: NEXT_LAYER_ID.fetch_add(1, Ordering::Relaxed), ..l.clone() };
            map.insert(l.id, c.id);
            c
        }).collect();
        for c in &mut copies {
            if let Some(p) = c.parent {
                if let Some(&np) = map.get(&p) {
                    c.parent = Some(np);
                }
            }
        }
        let head = copies.last_mut().expect("group header");
        head.name = format!("{} copy", head.name);
        let at = *b.end() + 1;
        let n = copies.len();
        for (k, c) in copies.into_iter().enumerate() {
            self.layers.insert(at + k, c);
        }
        self.active = at + n - 1;
    }

    /// Delete the active layer; the last layer can't be deleted.
    pub fn delete_layer(&mut self) -> bool {
        let b = self.block(self.active);
        // something other than empty groups has to remain
        if (0..self.layers.len()).all(|i| b.contains(&i) || self.layers[i].is_group) {
            return false;
        }
        self.layers.drain(b.clone());
        self.active = *b.start();
        self.active = self.active.saturating_sub(1).min(self.layers.len() - 1);
        true
    }

    /// Move the active layer up (towards the top) or down.
    /// Move the active layer (a group moves with everything inside) up or down one step.
    /// Steps into an open group next to it, and out of its own group at the group's edge.
    pub fn move_layer(&mut self, up: bool) -> bool {
        let b = self.block(self.active);
        let me = self.layers[*b.end()].parent;
        if up {
            let n = *b.end() + 1;
            if n >= self.layers.len() {
                return false;
            }
            if Some(self.layers[n].id) == me {
                // top of our group: leave it, ending up just above the group
                let up_parent = self.layers[n].parent;
                let len = b.end() - b.start() + 1;
                self.move_block(b.clone(), n + 1 - len);
                self.layers[self.active].parent = up_parent;
                return true;
            }
            // the sibling above us: a whole group (whose bottom layer is at n) or a layer
            let mut r = n;
            while self.layers[r].parent != me {
                match self.layers[r].parent.and_then(|id| self.index_of(id)) {
                    Some(p) => r = p,
                    None => break,
                }
            }
            if self.layers[r].is_group && !self.layers[r].collapsed {
                // step into it, as its bottom layer (no move needed: we're right below it)
                self.layers[*b.end()].parent = Some(self.layers[r].id);
                return true;
            }
            let len = b.end() - b.start() + 1;
            self.move_block(b.clone(), r + 1 - len);
        } else {
            if *b.start() == 0 {
                return false;
            }
            let n = *b.start() - 1;
            if let Some(pid) = me {
                if !self.is_inside(n, pid) {
                    // bottom of our group: step out below it (we're already at its edge)
                    let gp = self.index_of(pid).and_then(|g| self.layers[g].parent);
                    self.layers[*b.end()].parent = gp;
                    return true;
                }
            }
            // the sibling below: n is its top (a layer, or a group's header)
            if self.layers[n].is_group && !self.layers[n].collapsed {
                // step into it, as its top layer: swap with its header
                let gid = self.layers[n].id;
                self.move_block(b.clone(), n);
                self.layers[self.active].parent = Some(gid);
                return true;
            }
            let below = self.block(n);
            self.move_block(b.clone(), *below.start());
        }
        true
    }

    /// Merge the active layer into the one below it.
    pub fn merge_down(&mut self) -> bool {
        let i = self.active;
        if i >= self.layers.len() {
            return false;
        }
        if self.layers[i].is_group {
            return self.merge_group();
        }
        if i == 0 {
            return false;
        }
        let top = self.layers[i].clone();
        if self.layers[i - 1].no_pixels() || self.layers[i - 1].parent != top.parent {
            return false;
        }
        // two shape layers: the top's shapes join the layer below and stay editable
        if self.merges_as_shapes(i) {
            let shapes = top.vector.clone().expect("vector").shapes;
            let below = &mut self.layers[i - 1];
            below.vector.as_mut().expect("vector").shapes.extend(shapes);
            below.render_vector();
            self.layers.remove(i);
            self.active = i - 1;
            return true;
        }
        let below = &mut self.layers[i - 1];
        if let (Some(adj), true) = (&top.adjustment, top.visible) {
            // bake the adjustment into the layer below
            let before = below.pixels.clone();
            let dst = below.pixels_mut();
            adj.apply(dst, None);
            let mask = top.mask.clone().filter(|_| top.mask_enabled);
            let w = dst.width() as usize;
            dst.as_mut().par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                for x in 0..w {
                    let mut o = top.opacity;
                    if let Some(m) = &mask {
                        o *= m.as_raw()[y * w + x] as f32 / 255.0;
                    }
                    let i = (y * w + x) * 4;
                    let b = &before.as_raw()[i..i + 4];
                    let s = [row[x * 4], row[x * 4 + 1], row[x * 4 + 2], b[3]];
                    row[x * 4..x * 4 + 4].copy_from_slice(&composite_pixel([b[0], b[1], b[2], b[3]], s, o, top.blend));
                }
            });
        } else if top.visible {
            let top = Layer { pixels: top.shown_pixels(), ..top };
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
        // layers that were clipped to the merged layer now clip to the one it merged into
        true
    }

    /// Would merging layer `i` down keep its shapes? (Both shape layers, and the top one plain.)
    fn merges_as_shapes(&self, i: usize) -> bool {
        if i == 0 {
            return false;
        }
        let (t, b) = (&self.layers[i], &self.layers[i - 1]);
        t.vector.is_some()
            && b.vector.is_some()
            && t.visible
            && t.opacity >= 1.0
            && t.blend == BlendMode::Normal
            && t.mask.is_none()
            && t.effects.is_empty()
            && !t.clip
            && t.parent == b.parent
    }

    /// Combine the shapes on the active layer. With only one shape there, the shape layer
    /// below is merged in first (so: draw a circle, draw a star, then Subtract cuts the star out).
    pub fn combine_shapes(&mut self, op: crate::vector::BoolOp) -> Result<bool, String> {
        let n = self.active_layer().vector.as_ref().map_or(0, |v| v.shapes.len());
        if n == 0 {
            return Err("Pick a shape layer (drawn with the Shape or Pen tool).".into());
        }
        if n == 1 {
            if !self.merges_as_shapes(self.active) {
                return Err("Combining needs two shapes: draw another shape just above or below this one, or put both on one layer with Merge down.".into());
            }
            self.merge_down();
        }
        let l = self.active_layer_mut();
        let v = l.vector.as_mut().expect("vector layer");
        let shape = crate::vector::combine(&v.shapes, op).ok_or("Combining needs two shapes.")?;
        if shape.paths.is_empty() {
            return Err("Nothing would be left: the shapes don't overlap that way.".into());
        }
        v.shapes = vec![shape];
        l.render_vector();
        Ok(true)
    }

    /// Flatten the active group into one layer (what it shows, with its opacity applied).
    pub fn merge_group(&mut self) -> bool {
        let b = self.block(self.active);
        let head = self.layers[*b.end()].clone();
        let mut part = self.clone();
        // only the group, shown as if nothing else were there, and as if shown at full opacity
        // (a hidden or faded group keeps its contents; the merged layer takes over those settings)
        part.layers = self.layers[b.clone()].to_vec();
        for l in &mut part.layers {
            if l.id == head.id {
                l.parent = None;
                l.visible = true;
                l.opacity = 1.0;
            }
        }
        let img = part.composite();
        let mut merged = Layer::new(head.name.clone(), img);
        merged.parent = head.parent;
        merged.visible = head.visible;
        merged.opacity = head.opacity;
        merged.locked = head.locked;
        self.layers.drain(b.clone());
        self.layers.insert(*b.start(), merged);
        self.active = *b.start();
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
    fn adjustment_layer_recolours_what_is_below_only() {
        let mut d = Document::new(4, 1, [100, 100, 100, 255]).unwrap();
        d.add_layer(Layer::adjustment("Invert", Adjustment::Invert));
        let mut top = RgbaImage::new(4, 1);
        top.put_pixel(3, 0, Rgba([10, 10, 10, 255]));
        d.add_layer(Layer::new("above", top));
        let c = d.composite();
        assert_eq!(c.get_pixel(0, 0).0, [155, 155, 155, 255]);
        assert_eq!(c.get_pixel(3, 0).0, [10, 10, 10, 255], "layers above an adjustment are not changed by it");
        d.layers[1].opacity = 0.5;
        let p = d.composite().get_pixel(0, 0).0;
        assert!((p[0] as i32 - 128).abs() <= 1);
    }

    #[test]
    fn clipped_layer_only_shows_over_its_base() {
        let mut d = Document::new(4, 1, [0, 0, 0, 255]).unwrap();
        let mut base = RgbaImage::new(4, 1);
        base.put_pixel(1, 0, Rgba([0, 0, 255, 255]));
        d.add_layer(Layer::new("base", base));
        d.add_layer(Layer::filled("red", 4, 1, [255, 0, 0, 255]));
        d.layers[2].clip = true;
        let c = d.composite();
        assert_eq!(c.get_pixel(0, 0).0, [0, 0, 0, 255]);
        assert_eq!(c.get_pixel(1, 0).0, [255, 0, 0, 255]);
        // a clipped adjustment only changes the base's pixels
        d.layers[2] = Layer::adjustment("Invert", Adjustment::Invert);
        d.layers[2].clip = true;
        let c = d.composite();
        assert_eq!(c.get_pixel(0, 0).0, [0, 0, 0, 255]);
        assert_eq!(c.get_pixel(1, 0).0, [255, 255, 0, 255]);
        // hiding the base hides what is clipped to it
        d.layers[1].visible = false;
        assert_eq!(d.composite().get_pixel(1, 0).0, [0, 0, 0, 255]);
    }

    #[test]
    fn layer_styles_are_composited_and_match_in_pieces() {
        use crate::effects::{EffectEntry, LayerEffect};
        let mut d = Document::new(60, 40, [255, 255, 255, 255]).unwrap();
        let mut px = RgbaImage::new(60, 40);
        for y in 10..20 {
            for x in 10..20 {
                px.put_pixel(x, y, Rgba([255, 0, 0, 255]));
            }
        }
        let mut l = Layer::new("box", px);
        l.effects = vec![EffectEntry { effect: LayerEffect::DropShadow { color: [0, 0, 0, 255], opacity: 1.0, angle_deg: 135.0, distance: 6.0, size: 2.0, spread: 0.0 }, enabled: true }];
        d.add_layer(l);
        let full = d.composite();
        assert!(full.get_pixel(23, 23).0[0] < 200, "shadow below-right of the box");
        assert_eq!(full.get_pixel(15, 15).0, [255, 0, 0, 255]);
        // compositing a small area must give exactly the same pixels as the full composite
        let mut part = RgbaImage::new(60, 40);
        d.composite_into(&mut part, Rect::new(18, 18, 10, 10));
        for y in 18..28 {
            for x in 18..28 {
                assert_eq!(part.get_pixel(x, y), full.get_pixel(x, y), "at {x},{y}");
            }
        }
        // disabled styles do nothing
        d.layers[1].effects[0].enabled = false;
        assert_eq!(d.composite().get_pixel(23, 23).0, [255, 255, 255, 255]);
    }

    #[test]
    fn picking_several_layers() {
        let mut d = Document::new(4, 4, [0, 0, 0, 255]).unwrap();
        for _ in 0..4 {
            d.new_empty_layer(); // Background, Layer 2..5
        }
        let name = |d: &Document| d.layers.iter().map(|l| if l.is_group { format!("[{}]", l.name) } else { l.name.clone() }).collect::<Vec<_>>().join(",");
        d.pick_only(1);
        d.toggle_pick(3);
        assert_eq!(d.picks(), vec![1, 3]);
        assert!(d.is_picked(1) && d.is_picked(3) && !d.is_picked(2));
        // picking another way (e.g. a new layer becoming active) ends the multi-pick
        d.active = 2;
        assert_eq!(d.picks(), vec![2]);
        d.tidy_picks(); // (every edit does this)
        d.active = 3;
        assert_eq!(d.picks(), vec![3], "an ended multi-pick doesn't come back");
        d.pick_only(1);
        d.toggle_pick(3);
        // Ctrl-click the active one again takes it out
        d.toggle_pick(3);
        assert_eq!(d.picks(), vec![1]);
        // range
        d.pick_only(1);
        d.pick_range(3);
        assert_eq!(d.picks(), vec![1, 2, 3]);
        // group them: they keep their order, and the group sits where the top one was
        d.group_picked();
        assert_eq!(name(&d), "Background,Layer 2,Layer 3,Layer 4,[Group 1],Layer 5");
        d.groups_ok().unwrap();
        // picks inside a picked group go along with it
        let g = d.active;
        d.toggle_pick(2);
        d.toggle_pick(5);
        assert_eq!(d.picks(), vec![4, 5], "the layer inside the group isn't picked on its own: {:?}", d.picks());
        // drag both below the background: order kept
        assert!(d.move_picked_to(0, DropPlace::Below));
        assert_eq!(name(&d), "Layer 2,Layer 3,Layer 4,[Group 1],Layer 5,Background");
        d.groups_ok().unwrap();
        let _ = g;
        // delete both; the background stays
        assert!(d.delete_picked());
        assert_eq!(name(&d), "Background");
        // deleting everything is refused
        d.new_empty_layer();
        d.pick_only(0);
        d.toggle_pick(1);
        assert!(!d.delete_picked());
        assert_eq!(d.layers.len(), 2);
    }

    #[test]
    fn random_layer_operations_keep_groups_in_shape() {
        let mut seed = 12345u64;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % n.max(1)
        };
        for _round in 0..40 {
            let mut d = Document::new(4, 4, [0, 0, 0, 255]).unwrap();
            for step in 0..120 {
                d.active = rnd(d.layers.len());
                let op = rnd(20);
                match op {
                    0 => d.new_empty_layer(),
                    1 => d.new_group(),
                    2 => d.group_active(),
                    3 => {
                        d.ungroup();
                    }
                    4 => {
                        d.move_layer(true);
                    }
                    5 => {
                        d.move_layer(false);
                    }
                    6 => d.duplicate_layer(),
                    7 => {
                        d.delete_layer();
                    }
                    8 => {
                        d.merge_down();
                    }
                    9 => {
                        let a = d.active;
                        d.layers[a].collapsed = !d.layers[a].collapsed;
                    }
                    11..=13 => {
                        let (s, t) = (rnd(d.layers.len()), rnd(d.layers.len()));
                        let place = [DropPlace::Above, DropPlace::Below, DropPlace::Into][op - 11];
                        let n = d.layers.len();
                        let moved = d.move_to(s, t, place);
                        assert_eq!(d.layers.len(), n);
                        if moved {
                            assert!(d.layers[d.active].id != 0);
                        }
                    }
                    14 | 15 => {
                        // pick a few layers (the random active layer above sometimes drops the set)
                        let i = rnd(d.layers.len());
                        if op == 14 { d.toggle_pick(i) } else { d.pick_range(i) }
                        let picks = d.picks();
                        assert!(picks.contains(&d.active) || picks.iter().any(|&p| d.block(p).contains(&d.active)), "step {step}: active not among picks");
                    }
                    16 => {
                        let n = d.picks().len();
                        let before: Vec<u64> = d.picks().iter().map(|&i| d.layers[i].id).collect();
                        d.group_picked();
                        if n > 1 {
                            let g = d.layers[d.active].id;
                            let inside: Vec<u64> = d.layers.iter().filter(|l| l.parent == Some(g)).map(|l| l.id).collect();
                            assert_eq!(inside, before, "step {step}: grouped layers lost their order");
                        }
                    }
                    17 => {
                        d.delete_picked();
                    }
                    18 => {
                        let t = rnd(d.layers.len());
                        let place = [DropPlace::Above, DropPlace::Below, DropPlace::Into][rnd(3)];
                        let n = d.layers.len();
                        d.move_picked_to(t, place);
                        assert_eq!(d.layers.len(), n);
                    }
                    _ => {
                        let a = d.active;
                        d.layers[a].visible = !d.layers[a].visible;
                    }
                }
                assert!(d.active < d.layers.len(), "step {step} op {op}: active out of range");
                assert!(d.layers.iter().any(|l| !l.is_group), "step {step} op {op}: only groups left");
                if let Err(e) = d.groups_ok() {
                    panic!("step {step} op {op}: {e}\n{:?}", d.layers.iter().map(|l| (&l.name, l.is_group, l.parent)).collect::<Vec<_>>());
                }
                let _ = d.composite();
            }
        }
    }

    #[test]
    fn dragging_layers_into_and_out_of_groups() {
        let mut d = Document::new(4, 4, [0, 0, 0, 255]).unwrap();
        d.add_layer(Layer::filled("a", 4, 4, [0; 4]));
        d.add_layer(Layer::filled("b", 4, 4, [0; 4]));
        d.active = 1;
        d.group_active(); // [bg, a, G, b]
        let names = |d: &Document| d.layers.iter().map(|l| l.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&d), ["Background", "a", "Group 1", "b"]);
        // b into the group
        assert!(d.move_to(3, 2, DropPlace::Into));
        assert_eq!(names(&d), ["Background", "a", "b", "Group 1"]);
        assert_eq!(d.layers[2].parent, Some(d.layers[3].id));
        assert_eq!(d.active, 2);
        // background above b: joins the group (b is in it), as its top... below the header
        assert!(d.move_to(0, 2, DropPlace::Above));
        assert_eq!(names(&d), ["a", "b", "Background", "Group 1"]);
        assert!(d.layers[..3].iter().all(|l| l.parent == Some(d.layers[3].id)));
        // the group can't go into itself, and a layer dropped below the group goes under all of it
        assert!(!d.move_to(3, 1, DropPlace::Above));
        d.add_layer(Layer::filled("c", 4, 4, [0; 4]));
        let c = d.active;
        let g = d.layers.iter().position(|l| l.is_group).unwrap();
        assert!(d.move_to(c, g, DropPlace::Below));
        assert_eq!(d.layers[0].name, "c");
        assert_eq!(d.layers[0].parent, None);
        d.groups_ok().unwrap();
    }

    #[test]
    fn hidden_groups_merge_keep_contents_and_locks_reach_inside() {
        let mut d = Document::new(4, 4, [0, 0, 0, 255]).unwrap();
        d.add_layer(Layer::filled("red", 4, 4, [255, 0, 0, 255]));
        d.group_active();
        d.layers[2].visible = false;
        d.layers[2].opacity = 0.5;
        d.layers[2].locked = true;
        assert!(d.locked_at(1) && !d.locked_at(0));
        assert!(!d.effective(1).0);
        d.active = 2;
        assert!(d.merge_down());
        let m = &d.layers[1];
        assert_eq!(m.pixels.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert!(!m.visible && (m.opacity - 0.5).abs() < 1e-6 && m.locked);
        // text turned into shapes stays in its group
        let mut d = Document::new(40, 20, [0, 0, 0, 255]).unwrap();
        let t = crate::text::TextLayer { text: "Hi".into(), font: None, font_name: "b".into(), style: Default::default(), x: 2.0, y: 2.0 };
        d.add_layer(Layer::text("Hi", t, 40, 20));
        d.group_active();
        d.active = 1;
        let id = d.layers[1].id;
        assert!(d.active_layer_mut().text_to_shapes());
        assert!(d.layers[1].vector.is_some() && d.layers[1].text.is_none() && d.layers[1].id == id);
        assert_eq!(d.layers[1].parent, Some(d.layers[2].id));
        d.groups_ok().unwrap();
        // and the check does catch a layer that claims a group it isn't next to
        let mut bad = d.clone();
        bad.layers[0].parent = Some(bad.layers[2].id); // [bg in G, text not in G, G]
        bad.layers[1].parent = None;
        assert!(bad.groups_ok().is_err());
        // the last real layer can't be deleted out from under an empty group
        let mut d = Document::new(4, 4, [0, 0, 0, 255]).unwrap();
        d.new_group();
        d.active = 0;
        assert!(!d.delete_layer());
    }

    #[test]
    fn groups_pass_down_visibility_and_opacity_and_move_as_one() {
        let mut d = Document::new(4, 4, [0, 0, 0, 255]).unwrap();
        d.add_layer(Layer::filled("red", 4, 4, [255, 0, 0, 255]));
        d.group_active(); // [bg, red, G]
        assert!(d.layers[2].is_group && d.layers[1].parent == Some(d.layers[2].id));
        assert_eq!(d.composite().get_pixel(0, 0).0, [255, 0, 0, 255]);
        d.layers[2].opacity = 0.5;
        let c = d.composite().get_pixel(0, 0).0;
        assert!((c[0] as i32 - 128).abs() <= 1, "{c:?}");
        d.layers[2].visible = false;
        assert_eq!(d.composite().get_pixel(0, 0).0, [0, 0, 0, 255]);
        d.layers[2].visible = true;
        d.layers[2].opacity = 1.0;
        // a layer on top, then move it down: it steps into the open group as its top layer
        d.active = 2;
        d.layers[2].collapsed = true; // (with the group open, a new layer would go inside it)
        d.add_layer(Layer::filled("blue", 4, 4, [0, 0, 255, 255])); // [bg, red, G, blue]
        d.layers[2].collapsed = false;
        assert_eq!(d.layers[3].parent, None);
        assert!(d.move_layer(false)); // into G: [bg, red, blue, G]
        assert_eq!(d.layers[2].name, "blue");
        assert_eq!(d.layers[2].parent, Some(d.layers[3].id));
        assert!(d.move_layer(true)); // top of G: steps out above it
        assert_eq!(d.layers[3].name, "blue");
        assert_eq!(d.layers[3].parent, None);
        // moving the group moves its layers too
        d.active = 2;
        d.layers[2].collapsed = true;
        assert!(d.move_layer(true)); // [bg, blue, red, G]
        assert_eq!(d.layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["Background", "blue", "red", "Group 1"]);
        // duplicate and delete whole groups
        d.duplicate_layer();
        assert_eq!(d.layers.len(), 6);
        assert_eq!(d.layers[4].parent, Some(d.layers[5].id));
        assert!(d.delete_layer());
        assert_eq!(d.layers.len(), 4);
        // merging a group flattens it into one layer
        d.active = 3;
        assert!(d.merge_down());
        assert_eq!(d.layers.len(), 3);
        assert!(!d.layers[2].is_group);
        assert_eq!(d.composite().get_pixel(0, 0).0, [255, 0, 0, 255]);
        // ungroup keeps the layers
        d.active = 2;
        d.group_active();
        assert!(d.ungroup());
        assert!(d.layers.iter().all(|l| !l.is_group && l.parent.is_none()));
    }

    #[test]
    fn merging_an_adjustment_down_bakes_it_in() {
        let mut d = Document::new(2, 1, [100, 100, 100, 255]).unwrap();
        d.add_layer(Layer::adjustment("Invert", Adjustment::Invert));
        let before = d.composite();
        assert!(d.merge_down());
        assert_eq!(d.layers.len(), 1);
        assert_eq!(d.composite(), before);
    }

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
