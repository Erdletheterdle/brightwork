//! Painting: brush, eraser and clone stamp strokes (with pen pressure), flood fill, gradients and colour picking.
//!
//! A stroke keeps the layer as it was when the stroke began, plus how much paint each pixel has received
//! so far. Each pixel is then recomputed from those two, so overlapping dabs within one stroke never build
//! up past the brush opacity, and a stroke is one undo step holding only the rectangle it touched.

use crate::blend::{composite_pixel, BlendMode};
use crate::document::{crop_image, Rect};
use image::{GrayImage, Rgba, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BrushMode {
    #[default]
    Paint,
    Erase,
    /// Copy from the same layer at an offset (clone stamp).
    Clone { dx: i32, dy: i32 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Brush {
    /// Diameter in pixels at full pressure.
    pub size: f32,
    /// 0 = very soft edge, 1 = hard edge.
    pub hardness: f32,
    /// Most paint a single stroke can lay down (0..1).
    pub opacity: f32,
    /// Paint per dab (0..1); lower builds up gradually within the stroke.
    pub flow: f32,
    /// Distance between dabs as a fraction of the diameter.
    pub spacing: f32,
    pub color: [u8; 4],
    pub mode: BrushMode,
    /// Pen pressure scales the size (else only opacity, if `pressure_opacity`).
    pub pressure_size: bool,
    pub pressure_opacity: bool,
}

impl Default for Brush {
    fn default() -> Self {
        Brush {
            size: 30.0,
            hardness: 0.7,
            opacity: 1.0,
            flow: 1.0,
            spacing: 0.15,
            color: [0, 0, 0, 255],
            mode: BrushMode::Paint,
            pressure_size: true,
            pressure_opacity: false,
        }
    }
}

const TILE: u32 = 64;

pub struct Stroke {
    pub brush: Brush,
    before: Arc<RgbaImage>,
    /// Paint received so far, 0..1, in 64×64 tiles allocated as the stroke reaches them.
    cover: HashMap<(u32, u32), Box<[f32]>>,
    last: Option<(f32, f32, f32)>,
    /// Distance travelled since the last dab.
    carry: f32,
    /// Everything this stroke has changed so far.
    pub dirty: Rect,
    selection: Option<Arc<GrayImage>>,
}

impl Stroke {
    /// Start a stroke on a layer whose current pixels are `layer`. The `Arc` is kept as "before".
    pub fn begin(brush: Brush, layer: &Arc<RgbaImage>, selection: Option<Arc<GrayImage>>) -> Self {
        Stroke { brush, before: layer.clone(), cover: HashMap::new(), last: None, carry: 0.0, dirty: Rect::default(), selection }
    }

    /// Continue the stroke to (x, y) with pen `pressure` (1.0 for a mouse). Returns the area that changed.
    pub fn to(&mut self, layer: &mut RgbaImage, x: f32, y: f32, pressure: f32) -> Rect {
        let pressure = pressure.clamp(0.05, 1.0);
        let mut changed = Rect::default();
        match self.last {
            None => {
                changed = self.dab(layer, x, y, pressure);
                self.carry = 0.0;
            }
            Some((lx, ly, lp)) => {
                let dist = ((x - lx).powi(2) + (y - ly).powi(2)).sqrt();
                let step = (self.brush.size * pressure * self.brush.spacing).max(0.5);
                let mut t = step - self.carry;
                while t <= dist {
                    let f = t / dist;
                    let r = self.dab(layer, lx + (x - lx) * f, ly + (y - ly) * f, lp + (pressure - lp) * f);
                    changed = changed.union(&r);
                    t += step;
                }
                self.carry = dist - (t - step);
            }
        }
        self.last = Some((x, y, pressure));
        self.dirty = self.dirty.union(&changed);
        changed
    }

    fn dab(&mut self, layer: &mut RgbaImage, cx: f32, cy: f32, pressure: f32) -> Rect {
        let (w, h) = layer.dimensions();
        let b = &self.brush;
        let radius = (b.size * if b.pressure_size { pressure } else { 1.0 } / 2.0).max(0.5);
        let flow = b.flow.clamp(0.0, 1.0) * if b.pressure_opacity { pressure } else { 1.0 };
        let area = Rect::from_f32_clipped(cx - radius - 1.0, cy - radius - 1.0, cx + radius + 1.0, cy + radius + 1.0, w, h);
        if area.is_empty() {
            return area;
        }
        let hard = b.hardness.clamp(0.0, 1.0);
        let inner = radius * hard;
        let opacity = b.opacity.clamp(0.0, 1.0);
        let (mode, color) = (b.mode, b.color);
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                // soft falloff from the hard core to the rim, with a 1 px anti-aliased edge
                let mut a = if d <= inner {
                    1.0
                } else if d >= radius + 0.5 {
                    0.0
                } else {
                    let t = ((d - inner) / (radius + 0.5 - inner).max(1e-3)).clamp(0.0, 1.0);
                    let s = 1.0 - t * t * (3.0 - 2.0 * t);
                    if hard >= 0.99 { (radius + 0.5 - d).clamp(0.0, 1.0) } else { s }
                };
                a *= flow;
                if a <= 0.0 {
                    continue;
                }
                let tile = self.cover.entry((x / TILE, y / TILE)).or_insert_with(|| vec![0.0; (TILE * TILE) as usize].into_boxed_slice());
                let c = &mut tile[((y % TILE) * TILE + x % TILE) as usize];
                *c += (1.0 - *c) * a;
                let mut strength = *c * opacity;
                if let Some(sel) = &self.selection {
                    strength *= sel.get_pixel(x, y).0[0] as f32 / 255.0;
                }
                let orig = self.before.get_pixel(x, y).0;
                let out = match mode {
                    BrushMode::Paint => composite_pixel(orig, color, strength, BlendMode::Normal),
                    BrushMode::Erase => [orig[0], orig[1], orig[2], (orig[3] as f32 * (1.0 - strength)).round() as u8],
                    BrushMode::Clone { dx, dy } => {
                        let (sx, sy) = (x as i64 + dx as i64, y as i64 + dy as i64);
                        if sx < 0 || sy < 0 || sx >= w as i64 || sy >= h as i64 {
                            orig
                        } else {
                            let src = self.before.get_pixel(sx as u32, sy as u32).0;
                            lerp_px(orig, src, strength)
                        }
                    }
                };
                layer.put_pixel(x, y, Rgba(out));
            }
        }
        area
    }

    /// The "before" pixels of everything the stroke touched, for the undo step.
    pub fn before_patch(&self) -> RgbaImage {
        crop_image(&self.before, self.dirty)
    }
}

fn lerp_px(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let mut o = [0u8; 4];
    for i in 0..4 {
        o[i] = (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t).round() as u8;
    }
    o
}

/// Flood fill. `sample` decides which pixels count as "the same" (usually the layer itself, or the
/// composite for "sample all layers"). Fills `layer` with `color` at `opacity`, inside the selection.
pub fn fill(
    layer: &mut RgbaImage,
    sample: &RgbaImage,
    x: u32,
    y: u32,
    color: [u8; 4],
    opacity: f32,
    tolerance: u8,
    contiguous: bool,
    selection: Option<&GrayImage>,
) -> Rect {
    let region = crate::selection::magic_wand(sample, x, y, tolerance, contiguous);
    let Some(bounds) = crate::selection::bounds(&region) else { return Rect::default() };
    let w = layer.width() as usize;
    layer.as_mut().par_chunks_mut(w * 4).enumerate().skip(bounds.y as usize).take(bounds.h as usize).for_each(|(y, row)| {
        for x in bounds.x as usize..bounds.right() as usize {
            let mut s = region.as_raw()[y * w + x] as f32 / 255.0 * opacity;
            if let Some(sel) = selection {
                s *= sel.as_raw()[y * w + x] as f32 / 255.0;
            }
            if s > 0.0 {
                let p = [row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]];
                row[x * 4..x * 4 + 4].copy_from_slice(&composite_pixel(p, color, s, BlendMode::Normal));
            }
        }
    });
    bounds
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GradientShape {
    #[default]
    Linear,
    Radial,
    Reflected,
}

/// Paint a gradient from (x0,y0) (colour `a`) to (x1,y1) (colour `b`) over the layer, inside the selection.
/// A little dither stops banding in smooth skies.
pub fn gradient(
    layer: &mut RgbaImage,
    from: (f32, f32),
    to: (f32, f32),
    a: [u8; 4],
    b: [u8; 4],
    shape: GradientShape,
    opacity: f32,
    selection: Option<&GrayImage>,
) {
    let w = layer.width() as usize;
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let len2 = (dx * dx + dy * dy).max(1e-6);
    let len = len2.sqrt();
    layer.as_mut().par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
        let mut seed = (y as u32).wrapping_mul(2654435761) ^ 0x9E37_79B9;
        for x in 0..w {
            let (px, py) = (x as f32 + 0.5 - from.0, y as f32 + 0.5 - from.1);
            let t = match shape {
                GradientShape::Linear => ((px * dx + py * dy) / len2).clamp(0.0, 1.0),
                GradientShape::Reflected => ((px * dx + py * dy) / len2).abs().clamp(0.0, 1.0),
                GradientShape::Radial => ((px * px + py * py).sqrt() / len).clamp(0.0, 1.0),
            };
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let dither = (seed as f32 / u32::MAX as f32 - 0.5) / 255.0;
            let mut c = [0u8; 4];
            for i in 0..4 {
                let v = a[i] as f32 / 255.0 + (b[i] as f32 - a[i] as f32) / 255.0 * t + dither;
                c[i] = (v * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            let mut s = opacity;
            if let Some(sel) = selection {
                s *= sel.as_raw()[y * w + x] as f32 / 255.0;
            }
            if s > 0.0 {
                let p = [row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]];
                row[x * 4..x * 4 + 4].copy_from_slice(&composite_pixel(p, c, s, BlendMode::Normal));
            }
        }
    });
}

/// Average colour in a square of `radius` around (x, y) (0 = the single pixel).
pub fn pick_color(img: &RgbaImage, x: u32, y: u32, radius: u32) -> Option<[u8; 4]> {
    let (w, h) = img.dimensions();
    if x >= w || y >= h {
        return None;
    }
    let r = Rect::new(x.saturating_sub(radius), y.saturating_sub(radius), radius * 2 + 1, radius * 2 + 1).intersect(&Rect::new(0, 0, w, h));
    let mut sum = [0u64; 4];
    for yy in r.y..r.bottom() {
        for xx in r.x..r.right() {
            let p = img.get_pixel(xx, yy).0;
            for i in 0..4 {
                sum[i] += p[i] as u64;
            }
        }
    }
    let n = (r.w * r.h) as u64;
    Some([(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, (sum[3] / n) as u8])
}

/// Fill the selection (or everything) with a colour.
pub fn fill_selection(layer: &mut RgbaImage, color: [u8; 4], selection: Option<&GrayImage>) {
    let w = layer.width() as usize;
    layer.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, p)| {
        let s = selection.map_or(1.0, |m| m.as_raw()[i] as f32 / 255.0);
        let _ = w;
        if s > 0.0 {
            let o = composite_pixel([p[0], p[1], p[2], p[3]], color, s, BlendMode::Normal);
            p.copy_from_slice(&o);
        }
    });
}

/// Clear (make transparent) the selection, or everything.
pub fn clear_selection(layer: &mut RgbaImage, selection: Option<&GrayImage>) {
    layer.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, p)| {
        let s = selection.map_or(1.0, |m| m.as_raw()[i] as f32 / 255.0);
        p[3] = (p[3] as f32 * (1.0 - s)).round() as u8;
    });
}

/// Copy the selected part of an image (outside the selection becomes transparent), cropped to its bounds.
pub fn copy_selection(img: &RgbaImage, selection: Option<&GrayImage>) -> Option<(RgbaImage, Rect)> {
    let full = Rect::new(0, 0, img.width(), img.height());
    let r = match selection {
        Some(m) => crate::selection::bounds(m)?,
        None => full,
    };
    let mut out = crop_image(img, r);
    if let Some(m) = selection {
        for (x, y, p) in out.enumerate_pixels_mut() {
            let s = m.get_pixel(x + r.x, y + r.y).0[0] as u32;
            p.0[3] = ((p.0[3] as u32 * s) / 255) as u8;
        }
    }
    Some((out, r))
}

/// Keep only pixels reachable from (x, y) through similar colours; used by the fill tool's preview.
pub fn region_size(sample: &RgbaImage, x: u32, y: u32, tolerance: u8) -> usize {
    let m = crate::selection::magic_wand(sample, x, y, tolerance, true);
    m.as_raw().iter().filter(|&&v| v > 0).count()
}

#[allow(dead_code)]
fn _queue_type_check(_: VecDeque<u8>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(w: u32, h: u32) -> Arc<RgbaImage> {
        Arc::new(RgbaImage::from_pixel(w, h, Rgba([255, 255, 255, 255])))
    }

    #[test]
    fn stroke_paints_and_does_not_build_up_past_opacity() {
        let before = blank(100, 100);
        let mut layer = (*before).clone();
        let brush = Brush { size: 20.0, hardness: 1.0, opacity: 0.5, color: [0, 0, 0, 255], ..Brush::default() };
        let mut s = Stroke::begin(brush, &before, None);
        s.to(&mut layer, 20.0, 50.0, 1.0);
        s.to(&mut layer, 80.0, 50.0, 1.0);
        s.to(&mut layer, 20.0, 50.0, 1.0); // back over the same line
        assert_eq!(layer.get_pixel(50, 50).0, [128, 128, 128, 255]);
        assert_eq!(layer.get_pixel(50, 5).0, [255, 255, 255, 255]);
        assert!(s.dirty.x <= 10 && s.dirty.right() >= 90);
        assert_eq!(s.before_patch().dimensions(), (s.dirty.w, s.dirty.h));
    }

    #[test]
    fn pressure_shrinks_the_brush() {
        let before = blank(100, 100);
        let mut layer = (*before).clone();
        let brush = Brush { size: 40.0, hardness: 1.0, color: [0, 0, 0, 255], ..Brush::default() };
        let mut s = Stroke::begin(brush, &before, None);
        let r = s.to(&mut layer, 50.0, 50.0, 0.25);
        assert!(r.w <= 14, "{r:?}");
    }

    #[test]
    fn eraser_and_selection() {
        let before = blank(50, 50);
        let mut layer = (*before).clone();
        let sel = Arc::new(crate::selection::rect(50, 50, Rect::new(0, 0, 25, 50)));
        let brush = Brush { size: 60.0, hardness: 1.0, mode: BrushMode::Erase, ..Brush::default() };
        let mut s = Stroke::begin(brush, &before, Some(sel));
        s.to(&mut layer, 25.0, 25.0, 1.0);
        assert_eq!(layer.get_pixel(10, 25).0[3], 0);
        assert_eq!(layer.get_pixel(40, 25).0[3], 255);
    }

    #[test]
    fn clone_stamp_copies_from_offset() {
        let mut img = RgbaImage::from_pixel(60, 20, Rgba([255, 255, 255, 255]));
        for y in 0..20 {
            for x in 0..20 {
                img.put_pixel(x, y, Rgba([255, 0, 0, 255]));
            }
        }
        let before = Arc::new(img.clone());
        let brush = Brush { size: 6.0, hardness: 1.0, mode: BrushMode::Clone { dx: -40, dy: 0 }, ..Brush::default() };
        let mut s = Stroke::begin(brush, &before, None);
        s.to(&mut img, 50.0, 10.0, 1.0);
        assert_eq!(img.get_pixel(50, 10).0, [255, 0, 0, 255]);
    }

    #[test]
    fn fill_gradient_and_pick() {
        let mut img = RgbaImage::from_pixel(10, 10, Rgba([255, 255, 255, 255]));
        for y in 0..10 {
            img.put_pixel(5, y, Rgba([0, 0, 0, 255]));
        }
        let sample = img.clone();
        let r = fill(&mut img, &sample, 0, 0, [255, 0, 0, 255], 1.0, 10, true, None);
        assert_eq!(r, Rect::new(0, 0, 5, 10));
        assert_eq!(img.get_pixel(7, 0).0, [255, 255, 255, 255]);
        assert_eq!(pick_color(&img, 0, 0, 0), Some([255, 0, 0, 255]));
        assert_eq!(pick_color(&img, 99, 0, 0), None);

        let mut g = RgbaImage::new(101, 1);
        gradient(&mut g, (0.0, 0.0), (101.0, 0.0), [0, 0, 0, 255], [255, 255, 255, 255], GradientShape::Linear, 1.0, None);
        let mid = g.get_pixel(50, 0).0[0] as i32;
        assert!((mid - 127).abs() <= 2, "{mid}");
        assert!(g.get_pixel(0, 0).0[0] <= 2 && g.get_pixel(100, 0).0[0] >= 253);
    }

    #[test]
    fn copy_selection_crops_and_masks() {
        let img = RgbaImage::from_pixel(10, 10, Rgba([9, 9, 9, 255]));
        let sel = crate::selection::rect(10, 10, Rect::new(2, 2, 3, 4));
        let (c, r) = copy_selection(&img, Some(&sel)).unwrap();
        assert_eq!((c.dimensions(), r), ((3, 4), Rect::new(2, 2, 3, 4)));
        assert!(copy_selection(&img, Some(&GrayImage::new(10, 10))).is_none());
    }
}
