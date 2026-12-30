//! Retouching: dodge, burn, sponge, smudge, blur, sharpen and spot-heal brush strokes, plus content-aware fill.
//!
//! Strokes work like `paint::Stroke`: dabs are laid along the pointer path at `spacing` × diameter, each dab
//! is a soft round footprint from `size`/`hardness` (pen pressure scales the size), the selection mask scales
//! the effect, and the stroke keeps the layer as it was when it began so `before_patch()` can feed undo.
//!
//! Dodge, burn, sponge, blur and sharpen are recomputed from the "before" pixels and a per-pixel coverage
//! (0..1, accumulated as in paint.rs), so going over the same spot within one stroke never builds up past one
//! full pass. Smudge is inherently cumulative (it drags the current pixels). Spot heal only marks coverage
//! while dragging and does its work in `finish`, with the same inpainting as `content_aware_fill`.
//! None of the brushes change alpha.

use crate::color::{clamp_u8, hsl_to_rgb, luma, rgb_to_hsl};
use crate::document::{crop_image, Rect};
use image::{GrayImage, Rgba, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// Tonal range a dodge or burn stroke works on most.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Range {
    Shadows,
    #[default]
    Midtones,
    Highlights,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RetouchKind {
    /// Lighten. `exposure` 0..1 is the most one stroke can do.
    Dodge { range: Range, exposure: f32 },
    /// Darken. `exposure` 0..1 is the most one stroke can do.
    Burn { range: Range, exposure: f32 },
    /// Add (`saturate`) or remove saturation; `amount` 0..1.
    Sponge { saturate: bool, amount: f32 },
    /// Drag colour along the stroke; `strength` 0..1 is how long the picked-up colour lasts.
    Smudge { strength: f32 },
    /// Local blur; `strength` 0..1 mixes towards a Gaussian blur whose radius follows the brush size.
    Blur { strength: f32 },
    /// Local unsharp mask; `strength` 0..1.
    Sharpen { strength: f32 },
    /// Paint over a blemish; on `finish` the area is filled from nearby texture and blended in.
    SpotHeal,
}

impl Default for RetouchKind {
    fn default() -> Self {
        RetouchKind::Dodge { range: Range::Midtones, exposure: 0.5 }
    }
}

impl RetouchKind {
    /// Sensible defaults for each tool, for tool pickers.
    pub fn dodge() -> Self {
        RetouchKind::Dodge { range: Range::Midtones, exposure: 0.5 }
    }
    pub fn burn() -> Self {
        RetouchKind::Burn { range: Range::Midtones, exposure: 0.5 }
    }
    pub fn sponge() -> Self {
        RetouchKind::Sponge { saturate: false, amount: 0.5 }
    }
    pub fn smudge() -> Self {
        RetouchKind::Smudge { strength: 0.5 }
    }
    pub fn blur() -> Self {
        RetouchKind::Blur { strength: 0.5 }
    }
    pub fn sharpen() -> Self {
        RetouchKind::Sharpen { strength: 0.5 }
    }
}

const TILE: u32 = 64;

/// What smudge has picked up, indexed by offset from the dab centre.
struct Carry {
    half: i32,
    n: usize,
    rgb: Vec<[f32; 3]>,
    set: Vec<bool>,
}

pub struct RetouchStroke {
    pub kind: RetouchKind,
    /// Diameter in pixels at full pressure.
    pub size: f32,
    /// 0 = very soft edge, 1 = hard edge.
    pub hardness: f32,
    /// Distance between dabs as a fraction of the diameter.
    pub spacing: f32,
    /// Everything this stroke has changed so far.
    pub dirty: Rect,
    before: Arc<RgbaImage>,
    selection: Option<Arc<GrayImage>>,
    /// Coverage so far, 0..1, in 64×64 tiles allocated as the stroke reaches them.
    cover: HashMap<(u32, u32), Box<[f32]>>,
    /// Blurred "before" RGB, per tile, for blur and sharpen.
    blurred: HashMap<(u32, u32), Box<[[f32; 3]]>>,
    sigma: f32,
    carry_buf: Option<Carry>,
    last: Option<(f32, f32, f32)>,
    carry: f32,
    /// Bounds of everything a spot-heal stroke has marked.
    marked: Rect,
    finished: bool,
}

impl RetouchStroke {
    /// Start a stroke on a layer whose current pixels are `layer`. The `Arc` is kept as "before".
    pub fn begin(kind: RetouchKind, size: f32, hardness: f32, spacing: f32, layer: &Arc<RgbaImage>, selection: Option<Arc<GrayImage>>) -> Self {
        let size = size.max(1.0);
        let sigma = match kind {
            RetouchKind::Blur { .. } => (size * 0.05).clamp(1.0, 10.0),
            RetouchKind::Sharpen { .. } => (size * 0.02).clamp(0.7, 2.5),
            _ => 1.0,
        };
        let carry_buf = matches!(kind, RetouchKind::Smudge { .. }).then(|| {
            let half = (size / 2.0).ceil() as i32 + 2;
            let n = (2 * half + 1) as usize;
            Carry { half, n, rgb: vec![[0.0; 3]; n * n], set: vec![false; n * n] }
        });
        RetouchStroke {
            kind,
            size,
            hardness: hardness.clamp(0.0, 1.0),
            spacing: spacing.max(0.01),
            dirty: Rect::default(),
            before: layer.clone(),
            selection,
            cover: HashMap::new(),
            blurred: HashMap::new(),
            sigma,
            carry_buf,
            last: None,
            carry: 0.0,
            marked: Rect::default(),
            finished: false,
        }
    }

    /// Continue the stroke to (x, y) with pen `pressure` (1.0 for a mouse). Returns the area that changed
    /// (empty for spot heal, which only marks; see `marked_area`).
    pub fn to(&mut self, layer: &mut RgbaImage, x: f32, y: f32, pressure: f32) -> Rect {
        if self.finished {
            return Rect::default();
        }
        let pressure = pressure.clamp(0.05, 1.0);
        let mut changed = Rect::default();
        match self.last {
            None => {
                changed = self.dab(layer, x, y, pressure);
                self.carry = 0.0;
            }
            Some((lx, ly, lp)) => {
                let dist = ((x - lx).powi(2) + (y - ly).powi(2)).sqrt();
                let step = (self.size * pressure * self.spacing).max(0.5);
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

    /// Called on pen/mouse up. Spot heal does its work here over the whole marked area; the other kinds
    /// have nothing left to do and return an empty rect.
    pub fn finish(&mut self, layer: &mut RgbaImage) -> Rect {
        if self.finished {
            return Rect::default();
        }
        self.finished = true;
        if self.kind != RetouchKind::SpotHeal {
            return Rect::default();
        }
        let r = self.spot_heal(layer);
        self.dirty = self.dirty.union(&r);
        r
    }

    /// The "before" pixels of everything the stroke touched, for the undo step.
    pub fn before_patch(&self) -> RgbaImage {
        crop_image(&self.before, self.dirty)
    }

    /// Bounds of the area a spot-heal stroke has marked so far (for drawing an overlay while dragging).
    pub fn marked_area(&self) -> Rect {
        self.marked
    }

    /// Coverage of the marked area as a mask cropped to `marked_area()` (for an overlay while dragging).
    pub fn marked_mask(&self) -> GrayImage {
        let m = self.marked;
        GrayImage::from_fn(m.w, m.h, |x, y| image::Luma([clamp_u8(self.coverage(m.x + x, m.y + y) * 255.0)]))
    }

    fn coverage(&self, x: u32, y: u32) -> f32 {
        self.cover.get(&(x / TILE, y / TILE)).map_or(0.0, |t| t[((y % TILE) * TILE + x % TILE) as usize])
    }

    fn sel(&self, x: u32, y: u32) -> f32 {
        self.selection.as_ref().map_or(1.0, |s| s.get_pixel(x, y).0[0] as f32 / 255.0)
    }

    fn dab(&mut self, layer: &mut RgbaImage, cx: f32, cy: f32, pressure: f32) -> Rect {
        let (w, h) = layer.dimensions();
        let radius = (self.size * pressure / 2.0).max(0.5);
        let area = Rect::from_f32_clipped(cx - radius - 1.0, cy - radius - 1.0, cx + radius + 1.0, cy + radius + 1.0, w, h);
        if area.is_empty() {
            return area;
        }
        let hard = self.hardness;
        match self.kind.clone() {
            RetouchKind::Smudge { strength } => self.smudge_dab(layer, area, cx, cy, radius, strength.clamp(0.0, 1.0)),
            RetouchKind::SpotHeal => {
                for y in area.y..area.bottom() {
                    for x in area.x..area.right() {
                        let a = falloff(x, y, cx, cy, radius, hard);
                        if a > 0.0 {
                            let c = self.cover_mut(x, y);
                            *c += (1.0 - *c) * a;
                        }
                    }
                }
                self.marked = self.marked.union(&area);
                Rect::default()
            }
            kind => {
                if matches!(kind, RetouchKind::Blur { .. } | RetouchKind::Sharpen { .. }) {
                    self.ensure_blurred(area);
                }
                let mut changed = Rect::default();
                for y in area.y..area.bottom() {
                    for x in area.x..area.right() {
                        let a = falloff(x, y, cx, cy, radius, hard);
                        if a <= 0.0 {
                            continue;
                        }
                        let c = {
                            let c = self.cover_mut(x, y);
                            *c += (1.0 - *c) * a;
                            *c
                        };
                        let k = c * self.sel(x, y);
                        if k <= 0.0 {
                            continue;
                        }
                        let orig = self.before.get_pixel(x, y).0;
                        let out = match &kind {
                            RetouchKind::Dodge { range, exposure } => tone(orig, *range, k * exposure.clamp(0.0, 1.0), true),
                            RetouchKind::Burn { range, exposure } => tone(orig, *range, k * exposure.clamp(0.0, 1.0), false),
                            RetouchKind::Sponge { saturate, amount } => sponge(orig, *saturate, k * amount.clamp(0.0, 1.0)),
                            RetouchKind::Blur { strength } => {
                                let b = self.blurred_px(x, y);
                                mix_rgb(orig, b, k * strength.clamp(0.0, 1.0))
                            }
                            RetouchKind::Sharpen { strength } => {
                                let b = self.blurred_px(x, y);
                                mix_rgb(orig, b, -2.0 * k * strength.clamp(0.0, 1.0))
                            }
                            _ => orig,
                        };
                        layer.put_pixel(x, y, Rgba(out));
                        changed = changed.union(&Rect::new(x, y, 1, 1));
                    }
                }
                changed
            }
        }
    }

    fn cover_mut(&mut self, x: u32, y: u32) -> &mut f32 {
        let tile = self.cover.entry((x / TILE, y / TILE)).or_insert_with(|| vec![0.0; (TILE * TILE) as usize].into_boxed_slice());
        &mut tile[((y % TILE) * TILE + x % TILE) as usize]
    }

    fn ensure_blurred(&mut self, area: Rect) {
        let mut missing = Vec::new();
        for ty in area.y / TILE..=(area.bottom() - 1) / TILE {
            for tx in area.x / TILE..=(area.right() - 1) / TILE {
                if !self.blurred.contains_key(&(tx, ty)) {
                    missing.push((tx, ty));
                }
            }
        }
        let (img, sigma) = (&*self.before, self.sigma);
        let tiles: Vec<_> = missing.into_par_iter().map(|(tx, ty)| ((tx, ty), blur_tile(img, tx, ty, sigma))).collect();
        self.blurred.extend(tiles);
    }

    fn blurred_px(&self, x: u32, y: u32) -> [f32; 3] {
        let tw = (TILE).min(self.before.width() - (x / TILE) * TILE);
        self.blurred[&(x / TILE, y / TILE)][((y % TILE) * tw + x % TILE) as usize]
    }

    fn smudge_dab(&mut self, layer: &mut RgbaImage, area: Rect, cx: f32, cy: f32, radius: f32, strength: f32) -> Rect {
        let first = self.last.is_none();
        let (icx, icy) = (cx.floor() as i32, cy.floor() as i32);
        let hard = self.hardness;
        let mut changed = Rect::default();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let sel = self.sel(x, y);
                let carry = self.carry_buf.as_mut().unwrap();
                let (ox, oy) = (x as i32 - icx + carry.half, y as i32 - icy + carry.half);
                if ox < 0 || oy < 0 || ox >= carry.n as i32 || oy >= carry.n as i32 {
                    continue;
                }
                let ci = oy as usize * carry.n + ox as usize;
                let p = layer.get_pixel(x, y).0;
                let px = [p[0] as f32, p[1] as f32, p[2] as f32];
                if first || !carry.set[ci] {
                    carry.rgb[ci] = px;
                    carry.set[ci] = true;
                    if first {
                        continue;
                    }
                }
                let c = &mut carry.rgb[ci];
                for i in 0..3 {
                    c[i] = strength * c[i] + (1.0 - strength) * px[i];
                }
                let a = falloff(x, y, cx, cy, radius, hard) * sel;
                if a <= 0.0 {
                    continue;
                }
                let out = [
                    clamp_u8(px[0] + (c[0] - px[0]) * a),
                    clamp_u8(px[1] + (c[1] - px[1]) * a),
                    clamp_u8(px[2] + (c[2] - px[2]) * a),
                    p[3],
                ];
                if out != p {
                    layer.put_pixel(x, y, Rgba(out));
                    changed = changed.union(&Rect::new(x, y, 1, 1));
                }
            }
        }
        changed
    }

    fn spot_heal(&mut self, layer: &mut RgbaImage) -> Rect {
        const GROW: u32 = 3;
        let (w, h) = layer.dimensions();
        let m = self.marked;
        if m.is_empty() {
            return Rect::default();
        }
        let e = Rect::from_f32_clipped(
            m.x as f32 - (GROW + 1) as f32,
            m.y as f32 - (GROW + 1) as f32,
            (m.right() + GROW + 1) as f32,
            (m.bottom() + GROW + 1) as f32,
            w,
            h,
        );
        let (ew, eh) = (e.w as usize, e.h as usize);
        let mut painted = vec![false; ew * eh];
        for y in 0..eh {
            for x in 0..ew {
                let (gx, gy) = (e.x + x as u32, e.y + y as u32);
                painted[y * ew + x] = self.coverage(gx, gy) > 0.15 && self.sel(gx, gy) > 0.0;
            }
        }
        if !painted.iter().any(|&p| p) {
            return Rect::default();
        }
        let inner = dilate(&painted, ew, eh, 1);
        let hole = dilate(&painted, ew, eh, GROW as usize);
        let fill = inpaint(&self.before, e, &hole);
        // soft edge: box blur of the slightly grown mark, whose support stays inside the filled area
        let weight = box_blur(&inner.iter().map(|&b| b as u8 as f32).collect::<Vec<_>>(), ew, eh, (GROW - 1) as usize);
        let mut changed = Rect::default();
        for y in 0..eh {
            for x in 0..ew {
                let i = y * ew + x;
                let (gx, gy) = (e.x + x as u32, e.y + y as u32);
                let k = weight[i] * self.sel(gx, gy);
                if k <= 0.0 || !hole[i] {
                    continue;
                }
                let o = self.before.get_pixel(gx, gy).0;
                let f = fill[i];
                let mut out = o;
                for c in 0..4 {
                    out[c] = clamp_u8(o[c] as f32 + (f[c] - o[c] as f32) * k);
                }
                if out != o {
                    layer.put_pixel(gx, gy, Rgba(out));
                    changed = changed.union(&Rect::new(gx, gy, 1, 1));
                }
            }
        }
        changed
    }
}

/// Dab footprint at pixel (x, y): hard core, smoothstep falloff to the rim, 1 px anti-aliased edge (as paint.rs).
#[inline]
fn falloff(x: u32, y: u32, cx: f32, cy: f32, radius: f32, hard: f32) -> f32 {
    let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
    let inner = radius * hard;
    if d <= inner {
        1.0
    } else if d >= radius + 0.5 {
        0.0
    } else if hard >= 0.99 {
        (radius + 0.5 - d).clamp(0.0, 1.0)
    } else {
        let t = ((d - inner) / (radius + 0.5 - inner).max(1e-3)).clamp(0.0, 1.0);
        1.0 - t * t * (3.0 - 2.0 * t)
    }
}

/// Dodge (lighten) or burn (darken) by a gamma curve whose strength depends on the pixel's tonal range.
fn tone(p: [u8; 4], range: Range, k: f32, lighten: bool) -> [u8; 4] {
    let l = luma(p[0], p[1], p[2]) / 255.0;
    let wgt = match range {
        Range::Shadows => (1.0 - l).powi(2),
        Range::Midtones => 1.0 - (2.0 * l - 1.0).powi(2),
        Range::Highlights => l * l,
    };
    let g = 1.0 + k * (0.15 + 0.85 * wgt);
    let g = if lighten { 1.0 / g } else { g };
    let f = |v: u8| clamp_u8((v as f32 / 255.0).powf(g) * 255.0);
    [f(p[0]), f(p[1]), f(p[2]), p[3]]
}

fn sponge(p: [u8; 4], saturate: bool, k: f32) -> [u8; 4] {
    let (hh, s, l) = rgb_to_hsl(p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0);
    let s = if saturate { (s * (1.0 + k)).min(1.0) } else { s * (1.0 - k) };
    let (r, g, b) = hsl_to_rgb(hh, s, l);
    [clamp_u8(r * 255.0), clamp_u8(g * 255.0), clamp_u8(b * 255.0), p[3]]
}

/// `orig + (target - orig) * t` on RGB (t < 0 pushes away from target: unsharp mask).
fn mix_rgb(o: [u8; 4], t: [f32; 3], k: f32) -> [u8; 4] {
    let f = |i: usize| clamp_u8(o[i] as f32 + (t[i] - o[i] as f32) * k);
    [f(0), f(1), f(2), o[3]]
}

/// Alpha-weighted Gaussian blur of one 64×64 tile of `img` (RGB, unpremultiplied result).
fn blur_tile(img: &RgbaImage, tx: u32, ty: u32, sigma: f32) -> Box<[[f32; 3]]> {
    let (w, h) = img.dimensions();
    let (x0, y0) = (tx * TILE, ty * TILE);
    let (x1, y1) = ((x0 + TILE).min(w), (y0 + TILE).min(h));
    let k = (3.0 * sigma).ceil() as i32;
    let kern: Vec<f32> = (-k..=k).map(|i| (-((i * i) as f32) / (2.0 * sigma * sigma)).exp()).collect();
    let ry0 = (y0 as i32 - k).max(0) as u32;
    let ry1 = (y1 as i32 + k).min(h as i32) as u32;
    let tw = (x1 - x0) as usize;
    let raw = img.as_raw();
    let mut tmp = vec![[0f32; 4]; tw * (ry1 - ry0) as usize];
    for y in ry0..ry1 {
        let row = (y * w) as usize;
        for x in x0..x1 {
            let mut s = [0f32; 4];
            let lo = (x as i32 - k).max(0);
            let hi = (x as i32 + k).min(w as i32 - 1);
            for xx in lo..=hi {
                let kw = kern[(xx - x as i32 + k) as usize];
                let o = (row + xx as usize) * 4;
                let a = raw[o + 3] as f32 / 255.0 * kw;
                s[0] += raw[o] as f32 * a;
                s[1] += raw[o + 1] as f32 * a;
                s[2] += raw[o + 2] as f32 * a;
                s[3] += a;
            }
            tmp[(y - ry0) as usize * tw + (x - x0) as usize] = s;
        }
    }
    let mut out = vec![[0f32; 3]; tw * (y1 - y0) as usize];
    for y in y0..y1 {
        let lo = (y as i32 - k).max(ry0 as i32);
        let hi = (y as i32 + k).min(ry1 as i32 - 1);
        for x in 0..tw {
            let mut s = [0f32; 4];
            for yy in lo..=hi {
                let kw = kern[(yy - y as i32 + k) as usize];
                let t = tmp[(yy as u32 - ry0) as usize * tw + x];
                for c in 0..4 {
                    s[c] += t[c] * kw;
                }
            }
            out[(y - y0) as usize * tw + x] = if s[3] > 1e-6 {
                [s[0] / s[3], s[1] / s[3], s[2] / s[3]]
            } else {
                let p = img.get_pixel(x0 + x as u32, y).0;
                [p[0] as f32, p[1] as f32, p[2] as f32]
            };
        }
    }
    out.into_boxed_slice()
}

/// Square dilation of a boolean map by `r` pixels.
fn dilate(m: &[bool], w: usize, h: usize, r: usize) -> Vec<bool> {
    let mut tmp = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            let (lo, hi) = (x.saturating_sub(r), (x + r).min(w - 1));
            tmp[y * w + x] = m[y * w + lo..=y * w + hi].iter().any(|&b| b);
        }
    }
    let mut out = vec![false; w * h];
    for y in 0..h {
        let (lo, hi) = (y.saturating_sub(r), (y + r).min(h - 1));
        for x in 0..w {
            out[y * w + x] = (lo..=hi).any(|yy| tmp[yy * w + x]);
        }
    }
    out
}

/// Box blur (zero outside) of a float map, radius `r`.
fn box_blur(m: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let n = (2 * r + 1) as f32;
    let mut tmp = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let (lo, hi) = (x.saturating_sub(r), (x + r).min(w - 1));
            tmp[y * w + x] = m[y * w + lo..=y * w + hi].iter().sum::<f32>() / n;
        }
    }
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        let (lo, hi) = (y.saturating_sub(r), (y + r).min(h - 1));
        for x in 0..w {
            out[y * w + x] = (lo..=hi).map(|yy| tmp[yy * w + x]).sum::<f32>() / n;
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------
// Content-aware fill: multi-scale PatchMatch with EM-style voting (Wexler et al.), on a crop around the hole.
// ---------------------------------------------------------------------------------------------------------

/// Fill the selected area (mask > 127 means "remove this") with texture synthesised from the rest of the image
/// so the result blends in (multi-scale PatchMatch inpainting on a region around the hole). Pixels outside the
/// mask are never changed. Returns the changed rect (the bounds of the hole).
pub fn content_aware_fill(img: &mut RgbaImage, mask: &GrayImage) -> Rect {
    if img.dimensions() != mask.dimensions() || img.width() == 0 || img.height() == 0 {
        return Rect::default();
    }
    let (w, h) = mask.dimensions();
    let rows: Vec<Option<(u32, u32)>> = mask
        .as_raw()
        .par_chunks(w as usize)
        .map(|row| {
            let first = row.iter().position(|&v| v > 127)?;
            let last = row.iter().rposition(|&v| v > 127)?;
            Some((first as u32, last as u32))
        })
        .collect();
    let (mut x0, mut x1, mut y0, mut y1) = (u32::MAX, 0, u32::MAX, 0);
    for (y, r) in rows.iter().enumerate() {
        if let Some((a, b)) = r {
            x0 = x0.min(*a);
            x1 = x1.max(*b);
            y0 = y0.min(y as u32);
            y1 = y1.max(y as u32);
        }
    }
    if x0 == u32::MAX {
        return Rect::default();
    }
    let hb = Rect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1);
    let hole: Vec<bool> = (0..hb.h)
        .flat_map(|y| (0..hb.w).map(move |x| (x, y)))
        .map(|(x, y)| mask.as_raw()[((hb.y + y) * w + hb.x + x) as usize] > 127)
        .collect();
    let fill = inpaint(img, hb, &hole);
    let _ = h;
    for y in 0..hb.h {
        for x in 0..hb.w {
            let i = (y * hb.w + x) as usize;
            if hole[i] {
                let f = fill[i];
                img.put_pixel(hb.x + x, hb.y + y, Rgba([clamp_u8(f[0]), clamp_u8(f[1]), clamp_u8(f[2]), clamp_u8(f[3])]));
            }
        }
    }
    hb
}

/// Patch radius (7×7 patches).
const PR: i32 = 3;
const NP: f32 = ((2 * PR + 1) * (2 * PR + 1)) as f32;

struct Level {
    w: usize,
    h: usize,
    img: Vec<[f32; 4]>,
    hole: Vec<bool>,
}

/// Inpaint the pixels of `hb` flagged in `hole` (row-major over `hb`). Returns RGBA (0..255 floats) for every
/// pixel of `hb`; non-hole entries are the original pixels.
fn inpaint(src: &RgbaImage, hb: Rect, hole: &[bool]) -> Vec<[f32; 4]> {
    let (iw, ih) = src.dimensions();
    let m = hb.w.max(hb.h).max(32) as f32;
    let reg = Rect::from_f32_clipped(hb.x as f32 - m, hb.y as f32 - m, hb.right() as f32 + m, hb.bottom() as f32 + m, iw, ih);
    let (w, h) = (reg.w as usize, reg.h as usize);
    let mut img = vec![[0f32; 4]; w * h];
    img.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, p) in row.iter_mut().enumerate() {
            let s = src.get_pixel(reg.x + x as u32, reg.y + y as u32).0;
            *p = [s[0] as f32, s[1] as f32, s[2] as f32, s[3] as f32];
        }
    });
    let mut lhole = vec![false; w * h];
    let (ox, oy) = ((hb.x - reg.x) as usize, (hb.y - reg.y) as usize);
    for y in 0..hb.h as usize {
        for x in 0..hb.w as usize {
            lhole[(oy + y) * w + ox + x] = hole[y * hb.w as usize + x];
        }
    }
    let mut levels = vec![Level { w, h, img, hole: lhole }];
    let mut ext = hb.w.max(hb.h) as usize;
    while ext > 24 && levels.last().is_some_and(|l| l.w.min(l.h) >= 64) && levels.len() < 10 {
        let next = downsample(levels.last().unwrap());
        levels.push(next);
        ext = ext.div_ceil(2);
    }
    let n = levels.len();
    init_fill(&mut levels[n - 1]);
    let mut nnf: Vec<u32> = Vec::new();
    let mut prev_dims = (0, 0);
    for i in (0..n).rev() {
        let coarsest = i == n - 1;
        if !coarsest {
            let (fine, coarse) = levels.split_at_mut(i + 1);
            upsample(&mut fine[i], &coarse[0]);
        }
        let (em, pm) = if coarsest { (6, 3) } else if i == 0 { (2, 2) } else { (3, 2) };
        let init = (!nnf.is_empty()).then_some((nnf.as_slice(), prev_dims.0, prev_dims.1));
        let out = synthesize(&mut levels[i], init, em, pm, 0x9E37_79B9 ^ (i as u64 * 0x1000_0001));
        prev_dims = (levels[i].w, levels[i].h);
        nnf = out;
    }
    let l0 = &levels[0];
    let mut out = vec![[0f32; 4]; (hb.w * hb.h) as usize];
    for y in 0..hb.h as usize {
        for x in 0..hb.w as usize {
            out[y * hb.w as usize + x] = l0.img[(oy + y) * w + ox + x];
        }
    }
    out
}

fn downsample(l: &Level) -> Level {
    let (w, h) = (l.w.div_ceil(2), l.h.div_ceil(2));
    let mut img = vec![[0f32; 4]; w * h];
    let mut hole = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            let (mut s, mut n, mut any_hole) = ([0f32; 4], 0.0, false);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (fx, fy) = (2 * x + dx, 2 * y + dy);
                if fx >= l.w || fy >= l.h {
                    continue;
                }
                let i = fy * l.w + fx;
                if l.hole[i] {
                    any_hole = true;
                } else {
                    for c in 0..4 {
                        s[c] += l.img[i][c];
                    }
                    n += 1.0;
                }
            }
            hole[y * w + x] = any_hole;
            if n > 0.0 {
                img[y * w + x] = s.map(|v| v / n);
            }
        }
    }
    Level { w, h, img, hole }
}

/// Rough first guess at the coarsest level: onion-peel from the border inward, then smooth (membrane fill),
/// so the colour inside the hole already matches its surroundings.
fn init_fill(l: &mut Level) {
    let (w, h) = (l.w, l.h);
    let mut known: Vec<bool> = l.hole.iter().map(|&b| !b).collect();
    loop {
        let mut front = Vec::new();
        for y in 0..h {
            for x in 0..w {
                if known[y * w + x] {
                    continue;
                }
                let (mut s, mut n) = ([0f32; 4], 0.0);
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                        if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                            continue;
                        }
                        let j = ny as usize * w + nx as usize;
                        if known[j] {
                            for c in 0..4 {
                                s[c] += l.img[j][c];
                            }
                            n += 1.0;
                        }
                    }
                }
                if n > 0.0 {
                    front.push((y * w + x, s.map(|v| v / n)));
                }
            }
        }
        if front.is_empty() {
            break;
        }
        for (i, v) in front {
            l.img[i] = v;
            known[i] = true;
        }
    }
    for (i, k) in known.iter().enumerate() {
        if !k {
            l.img[i] = [128.0, 128.0, 128.0, 255.0];
        }
    }
    for _ in 0..40 {
        let prev = l.img.clone();
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                if !l.hole[i] {
                    continue;
                }
                let (mut s, mut n) = ([0f32; 4], 0.0);
                for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        continue;
                    }
                    let j = ny as usize * w + nx as usize;
                    for c in 0..4 {
                        s[c] += prev[j][c];
                    }
                    n += 1.0;
                }
                l.img[i] = s.map(|v| v / n);
            }
        }
    }
}

/// Bilinear upsample of the coarse level's (filled) image into the fine level's hole pixels.
fn upsample(fine: &mut Level, coarse: &Level) {
    let (cw, ch) = (coarse.w, coarse.h);
    let fw = fine.w;
    let hole = &fine.hole;
    fine.img.par_chunks_mut(fw).enumerate().for_each(|(y, row)| {
        for (x, p) in row.iter_mut().enumerate() {
            if !hole[y * fw + x] {
                continue;
            }
            let fx = ((x as f32 + 0.5) / 2.0 - 0.5).clamp(0.0, (cw - 1) as f32);
            let fy = ((y as f32 + 0.5) / 2.0 - 0.5).clamp(0.0, (ch - 1) as f32);
            let (x0, y0) = (fx as usize, fy as usize);
            let (x1, y1) = ((x0 + 1).min(cw - 1), (y0 + 1).min(ch - 1));
            let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
            let g = |xx: usize, yy: usize| coarse.img[yy * cw + xx];
            let (a, b, c, d) = (g(x0, y0), g(x1, y0), g(x0, y1), g(x1, y1));
            for k in 0..4 {
                p[k] = (a[k] * (1.0 - tx) + b[k] * tx) * (1.0 - ty) + (c[k] * (1.0 - tx) + d[k] * tx) * ty;
            }
        }
    });
}

#[inline]
fn rng_next(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

#[inline]
fn hash(a: u64) -> u64 {
    let mut z = a.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (z ^ (z >> 31)) | 1
}

/// Sum of squared differences between the patch at target (px, py) and the fully-inside source patch at
/// (qx, qy). Target pixels outside the level are skipped. Stops early once past `limit`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn patch_dist(img: &[[f32; 4]], w: usize, h: usize, px: i32, py: i32, qx: i32, qy: i32, limit: f32) -> f32 {
    let mut s = 0.0;
    for dy in -PR..=PR {
        let ty = py + dy;
        if ty < 0 || ty >= h as i32 {
            continue;
        }
        let trow = ty as usize * w;
        let srow = (qy + dy) as usize * w;
        for dx in -PR..=PR {
            let tx = px + dx;
            if tx < 0 || tx >= w as i32 {
                continue;
            }
            let a = img[trow + tx as usize];
            let b = img[srow + (qx + dx) as usize];
            let d0 = a[0] - b[0];
            let d1 = a[1] - b[1];
            let d2 = a[2] - b[2];
            let d3 = a[3] - b[3];
            s += d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3;
        }
        if s > limit {
            return s;
        }
    }
    s
}

/// PatchMatch + voting at one level. Returns the nearest-neighbour field (source index per target pixel).
fn synthesize(l: &mut Level, init: Option<(&[u32], usize, usize)>, em_iters: usize, pm_iters: usize, seed: u64) -> Vec<u32> {
    let (w, h) = (l.w, l.h);
    // integral image of the hole, for window counts
    let mut integ = vec![0u32; (w + 1) * (h + 1)];
    for y in 0..h {
        let mut run = 0;
        for x in 0..w {
            run += l.hole[y * w + x] as u32;
            integ[(y + 1) * (w + 1) + x + 1] = integ[y * (w + 1) + x + 1] + run;
        }
    }
    let count = |x: i32, y: i32| -> u32 {
        let (x0, y0) = ((x - PR).max(0) as usize, (y - PR).max(0) as usize);
        let (x1, y1) = (((x + PR + 1) as usize).min(w), ((y + PR + 1) as usize).min(h));
        integ[y1 * (w + 1) + x1] + integ[y0 * (w + 1) + x0] - integ[y0 * (w + 1) + x1] - integ[y1 * (w + 1) + x0]
    };
    let mut target = vec![false; w * h];
    let mut valid = vec![false; w * h];
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            let c = count(x, y);
            let i = y as usize * w + x as usize;
            target[i] = c > 0;
            valid[i] = c == 0 && x >= PR && y >= PR && x < w as i32 - PR && y < h as i32 - PR;
        }
    }
    let sources: Vec<u32> = (0..w * h).filter(|&i| valid[i]).map(|i| i as u32).collect();
    if sources.is_empty() {
        return Vec::new();
    }
    let mut nnf = vec![0u32; w * h];
    nnf.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, q) in row.iter_mut().enumerate() {
            let p = y * w + x;
            if !target[p] {
                continue;
            }
            let mut pick = None;
            if let Some((cn, cw, ch)) = init {
                let (cx, cy) = ((x / 2).min(cw - 1), (y / 2).min(ch - 1));
                let qc = cn[cy * cw + cx] as usize;
                let (qx, qy) = (2 * (qc % cw) + x % 2, 2 * (qc / cw) + y % 2);
                if qx < w && qy < h && valid[qy * w + qx] {
                    pick = Some((qy * w + qx) as u32);
                }
            }
            *q = pick.unwrap_or_else(|| sources[(hash(seed ^ p as u64) % sources.len() as u64) as usize]);
        }
    });
    let mut dist = vec![f32::INFINITY; w * h];
    for em in 0..em_iters {
        {
            let img = &l.img;
            dist.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
                for (x, d) in row.iter_mut().enumerate() {
                    let p = y * w + x;
                    if target[p] {
                        let q = nnf[p] as usize;
                        *d = patch_dist(img, w, h, x as i32, y as i32, (q % w) as i32, (q / w) as i32, f32::INFINITY);
                    }
                }
            });
        }
        for it in 0..pm_iters {
            pm_pass(&l.img, w, h, &target, &valid, &sources, &mut nnf, &mut dist, it, seed ^ hash((em * 31 + it) as u64));
        }
        vote(l, &target, &nnf, &dist);
    }
    nnf
}

#[allow(clippy::too_many_arguments)]
fn pm_pass(img: &[[f32; 4]], w: usize, h: usize, target: &[bool], valid: &[bool], sources: &[u32], nnf: &mut [u32], dist: &mut [f32], it: usize, seed: u64) {
    const BAND: usize = 8;
    let snap = nnf.to_vec();
    let rev = it % 2 == 1;
    let s: i32 = if rev { -1 } else { 1 };
    nnf.par_chunks_mut(BAND * w).zip(dist.par_chunks_mut(BAND * w)).enumerate().for_each(|(b, (nb, db))| {
        let y0 = b * BAND;
        let rows = nb.len() / w;
        let mut rng = hash(seed ^ (b as u64).wrapping_mul(0x2545_F491_4F6C_DD1D));
        for yi in 0..rows {
            let ly = if rev { rows - 1 - yi } else { yi };
            let y = y0 + ly;
            for xi in 0..w {
                let x = if rev { w - 1 - xi } else { xi };
                let p = y * w + x;
                if !target[p] {
                    continue;
                }
                let li = ly * w + x;
                let (mut best, mut bd) = (nb[li], db[li]);
                let try_q = |qx: i32, qy: i32, best: &mut u32, bd: &mut f32| {
                    if qx < 0 || qy < 0 || qx >= w as i32 || qy >= h as i32 {
                        return;
                    }
                    let q = qy as usize * w + qx as usize;
                    if !valid[q] || q as u32 == *best {
                        return;
                    }
                    let d = patch_dist(img, w, h, x as i32, y as i32, qx, qy, *bd);
                    if d < *bd {
                        *best = q as u32;
                        *bd = d;
                    }
                };
                // propagation from the horizontal and vertical neighbours already visited
                let nx = x as i32 - s;
                if nx >= 0 && nx < w as i32 && target[y * w + nx as usize] {
                    let q = nb[ly * w + nx as usize] as usize;
                    try_q((q % w) as i32 + s, (q / w) as i32, &mut best, &mut bd);
                }
                let ny = y as i32 - s;
                if ny >= 0 && ny < h as i32 && target[ny as usize * w + x] {
                    let ny = ny as usize;
                    let q = if ny >= y0 && ny < y0 + rows { nb[(ny - y0) * w + x] } else { snap[ny * w + x] } as usize;
                    try_q((q % w) as i32, (q / w) as i32 + s, &mut best, &mut bd);
                }
                // one fully random guess, then a shrinking random search around the best match
                let q = sources[(rng_next(&mut rng) % sources.len() as u64) as usize] as usize;
                try_q((q % w) as i32, (q / w) as i32, &mut best, &mut bd);
                let mut rad = w.max(h) as i32;
                while rad >= 1 {
                    let (bx, by) = ((best as usize % w) as i32, (best as usize / w) as i32);
                    let r = rng_next(&mut rng);
                    let span = (2 * rad + 1) as u64;
                    let qx = bx + (r % span) as i32 - rad;
                    let qy = by + ((r >> 32) % span) as i32 - rad;
                    try_q(qx.clamp(0, w as i32 - 1), qy.clamp(0, h as i32 - 1), &mut best, &mut bd);
                    rad /= 2;
                }
                nb[li] = best;
                db[li] = bd;
            }
        }
    });
}

/// Each hole pixel becomes the weighted average of what every overlapping target patch's match says it should be.
fn vote(l: &mut Level, target: &[bool], nnf: &[u32], dist: &[f32]) {
    let (w, h) = (l.w, l.h);
    let (sum, n) = target.iter().zip(dist).filter(|(t, _)| **t).fold((0.0f64, 0usize), |(s, n), (_, d)| (s + *d as f64, n + 1));
    let mean = if n > 0 { (sum / n as f64) as f32 / NP } else { 0.0 };
    let scale = 1.0 / (mean + 1.0);
    let img = &l.img;
    let hole = &l.hole;
    let mut out = img.clone();
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            if !hole[y * w + x] {
                continue;
            }
            let (mut acc, mut ws) = ([0f32; 4], 0f32);
            for dy in -PR..=PR {
                let py = y as i32 - dy;
                if py < 0 || py >= h as i32 {
                    continue;
                }
                for dx in -PR..=PR {
                    let px = x as i32 - dx;
                    if px < 0 || px >= w as i32 {
                        continue;
                    }
                    let p = py as usize * w + px as usize;
                    if !target[p] {
                        continue;
                    }
                    let q = nnf[p] as usize;
                    let (sx, sy) = ((q % w) as i32 + dx, (q / w) as i32 + dy);
                    let v = img[sy as usize * w + sx as usize];
                    let wt = (-(dist[p] / NP) * scale).exp().max(1e-12);
                    for c in 0..4 {
                        acc[c] += v[c] * wt;
                    }
                    ws += wt;
                }
            }
            if ws > 0.0 {
                *o = acc.map(|v| v / ws);
            }
        }
    });
    l.img = out;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::paste_image;

    fn noise(w: u32, h: u32, alpha: u8, seed: u64) -> RgbaImage {
        let mut s = hash(seed);
        RgbaImage::from_fn(w, h, |_, _| {
            let r = rng_next(&mut s);
            Rgba([60 + (r % 120) as u8, 60 + ((r >> 8) % 120) as u8, 60 + ((r >> 16) % 120) as u8, alpha])
        })
    }

    fn all_kinds() -> Vec<RetouchKind> {
        vec![
            RetouchKind::Dodge { range: Range::Midtones, exposure: 0.8 },
            RetouchKind::Burn { range: Range::Shadows, exposure: 0.8 },
            RetouchKind::Sponge { saturate: false, amount: 0.8 },
            RetouchKind::Sponge { saturate: true, amount: 0.8 },
            RetouchKind::Smudge { strength: 0.8 },
            RetouchKind::Blur { strength: 1.0 },
            RetouchKind::Sharpen { strength: 1.0 },
            RetouchKind::SpotHeal,
        ]
    }

    fn mean_luma(img: &RgbaImage, r: Rect) -> f32 {
        let mut s = 0.0;
        for y in r.y..r.bottom() {
            for x in r.x..r.right() {
                let p = img.get_pixel(x, y).0;
                s += luma(p[0], p[1], p[2]);
            }
        }
        s / (r.w * r.h) as f32
    }

    fn variance(img: &RgbaImage, r: Rect) -> f32 {
        let m = mean_luma(img, r);
        let mut s = 0.0;
        for y in r.y..r.bottom() {
            for x in r.x..r.right() {
                let p = img.get_pixel(x, y).0;
                s += (luma(p[0], p[1], p[2]) - m).powi(2);
            }
        }
        s / (r.w * r.h) as f32
    }

    fn stroke(kind: RetouchKind, img: &RgbaImage, sel: Option<Arc<GrayImage>>, pts: &[(f32, f32)], size: f32) -> (RgbaImage, RetouchStroke) {
        let before = Arc::new(img.clone());
        let mut layer = img.clone();
        let mut s = RetouchStroke::begin(kind, size, 0.5, 0.15, &before, sel);
        for &(x, y) in pts {
            s.to(&mut layer, x, y, 1.0);
        }
        s.finish(&mut layer);
        (layer, s)
    }

    #[test]
    fn every_kind_stays_inside_dab_and_selection_keeps_alpha_and_undoes() {
        let img = noise(80, 80, 200, 1);
        let sel = Arc::new(crate::selection::rect(80, 80, Rect::new(0, 0, 40, 80)));
        let size = 20.0;
        for kind in all_kinds() {
            let (layer, s) = stroke(kind.clone(), &img, Some(sel.clone()), &[(34.0, 40.0), (46.0, 40.0)], size);
            let extra = if kind == RetouchKind::SpotHeal { 4.0 } else { 0.0 };
            let mut changed = 0;
            for (x, y, p) in layer.enumerate_pixels() {
                let o = img.get_pixel(x, y).0;
                assert_eq!(p.0[3], o[3], "{kind:?} changed alpha");
                if p.0 != o {
                    changed += 1;
                    let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                    let dx = if fx < 34.0 { 34.0 - fx } else if fx > 46.0 { fx - 46.0 } else { 0.0 };
                    let d = (dx * dx + (fy - 40.0).powi(2)).sqrt();
                    assert!(d <= size / 2.0 + 1.0 + extra, "{kind:?} changed ({x},{y}) outside the dab");
                    assert!(x < 40, "{kind:?} changed ({x},{y}) outside the selection");
                    let r = s.dirty;
                    assert!(x >= r.x && x < r.right() && y >= r.y && y < r.bottom(), "{kind:?} dirty misses ({x},{y})");
                }
            }
            assert!(changed > 20, "{kind:?} changed only {changed} pixels");
            let mut undone = layer.clone();
            paste_image(&mut undone, &s.before_patch(), s.dirty.x, s.dirty.y);
            assert!(undone == img, "{kind:?} before_patch does not restore");
        }
    }

    #[test]
    fn dodge_lightens_burn_darkens_without_build_up() {
        let img = RgbaImage::from_pixel(60, 60, Rgba([100, 110, 120, 255]));
        let area = Rect::new(25, 25, 10, 10);
        let (once, _) = stroke(RetouchKind::dodge(), &img, None, &[(10.0, 30.0), (50.0, 30.0)], 20.0);
        let (thrice, _) = stroke(RetouchKind::dodge(), &img, None, &[(10.0, 30.0), (50.0, 30.0), (10.0, 30.0), (50.0, 30.0)], 20.0);
        assert!(mean_luma(&once, area) > mean_luma(&img, area) + 10.0);
        assert_eq!(once.get_pixel(30, 30), thrice.get_pixel(30, 30));
        let (burnt, _) = stroke(RetouchKind::burn(), &img, None, &[(10.0, 30.0), (50.0, 30.0)], 20.0);
        assert!(mean_luma(&burnt, area) < mean_luma(&img, area) - 10.0);
        // highlights range barely touches shadows
        let dark = RgbaImage::from_pixel(60, 60, Rgba([20, 20, 20, 255]));
        let (h, _) = stroke(RetouchKind::Dodge { range: Range::Highlights, exposure: 1.0 }, &dark, None, &[(30.0, 30.0)], 20.0);
        let (sh, _) = stroke(RetouchKind::Dodge { range: Range::Shadows, exposure: 1.0 }, &dark, None, &[(30.0, 30.0)], 20.0);
        assert!(sh.get_pixel(30, 30).0[0] > h.get_pixel(30, 30).0[0] + 5);
    }

    #[test]
    fn sponge_changes_saturation() {
        let img = RgbaImage::from_pixel(60, 60, Rgba([200, 90, 60, 255]));
        let sat = |p: [u8; 4]| rgb_to_hsl(p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0).1;
        let s0 = sat(img.get_pixel(30, 30).0);
        let (de, _) = stroke(RetouchKind::Sponge { saturate: false, amount: 0.8 }, &img, None, &[(10.0, 30.0), (50.0, 30.0)], 20.0);
        assert!(sat(de.get_pixel(30, 30).0) < s0 * 0.4);
        let (de2, _) = stroke(RetouchKind::Sponge { saturate: false, amount: 0.8 }, &img, None, &[(10.0, 30.0), (50.0, 30.0), (10.0, 30.0)], 20.0);
        assert_eq!(de.get_pixel(30, 30), de2.get_pixel(30, 30), "sponge built up past one pass");
        let muted = RgbaImage::from_pixel(60, 60, Rgba([150, 110, 100, 255]));
        let (up, _) = stroke(RetouchKind::Sponge { saturate: true, amount: 0.8 }, &muted, None, &[(30.0, 30.0)], 20.0);
        assert!(sat(up.get_pixel(30, 30).0) > sat(muted.get_pixel(30, 30).0) * 1.5);
    }

    #[test]
    fn smudge_drags_colour_along_the_stroke() {
        let img = RgbaImage::from_fn(100, 60, |x, _| if x < 50 { Rgba([220, 20, 20, 255]) } else { Rgba([240, 240, 240, 255]) });
        let (fwd, _) = stroke(RetouchKind::Smudge { strength: 0.8 }, &img, None, &[(40.0, 30.0), (75.0, 30.0)], 16.0);
        // white pixels ahead of the boundary become reddish
        let p = fwd.get_pixel(60, 30).0;
        assert!(p[1] < 180, "{p:?}");
        // red pixels behind the start stay red
        assert_eq!(fwd.get_pixel(25, 30).0, [220, 20, 20, 255]);
        // smudging the other way drags white into red instead
        let (back, _) = stroke(RetouchKind::Smudge { strength: 0.8 }, &img, None, &[(60.0, 30.0), (25.0, 30.0)], 16.0);
        assert!(back.get_pixel(40, 30).0[1] > 80);
        assert_eq!(back.get_pixel(60, 30).0, [240, 240, 240, 255]);
    }

    #[test]
    fn blur_reduces_and_sharpen_increases_local_variance() {
        let img = noise(80, 80, 255, 7);
        let area = Rect::new(35, 35, 10, 10);
        let v0 = variance(&img, area);
        let (b, _) = stroke(RetouchKind::Blur { strength: 1.0 }, &img, None, &[(40.0, 40.0)], 30.0);
        assert!(variance(&b, area) < v0 * 0.5, "{} vs {v0}", variance(&b, area));
        let smooth = {
            // softer image so sharpening has headroom to grow
            let mut l = img.clone();
            let before = Arc::new(img.clone());
            let mut s = RetouchStroke::begin(RetouchKind::Blur { strength: 0.7 }, 200.0, 1.0, 0.15, &before, None);
            s.to(&mut l, 40.0, 40.0, 1.0);
            l
        };
        let v1 = variance(&smooth, area);
        let (sh, _) = stroke(RetouchKind::Sharpen { strength: 1.0 }, &smooth, None, &[(40.0, 40.0)], 30.0);
        assert!(variance(&sh, area) > v1 * 1.3, "{} vs {v1}", variance(&sh, area));
    }

    #[test]
    fn spot_heal_removes_a_blemish() {
        // horizontal gradient with fine vertical stripes and a dark spot
        let clean = RgbaImage::from_fn(120, 120, |x, y| {
            let s = if x % 6 < 3 { 20 } else { 0 };
            Rgba([(80 + x / 2 + s) as u8, (100 + y / 4) as u8, 120, 255])
        });
        let mut img = clean.clone();
        for y in 55..65 {
            for x in 55..65 {
                img.put_pixel(x, y, Rgba([10, 10, 10, 255]));
            }
        }
        let (healed, s) = stroke(RetouchKind::SpotHeal, &img, None, &[(60.0, 60.0), (60.5, 60.0)], 18.0);
        assert!(!s.dirty.is_empty());
        let area = Rect::new(55, 55, 10, 10);
        let err = |a: &RgbaImage| {
            let mut e = 0.0;
            for y in area.y..area.bottom() {
                for x in area.x..area.right() {
                    let (p, q) = (a.get_pixel(x, y).0, clean.get_pixel(x, y).0);
                    e += (0..3).map(|c| (p[c] as f32 - q[c] as f32).abs()).sum::<f32>() / 3.0;
                }
            }
            e / 100.0
        };
        assert!(err(&healed) < 12.0, "healed error {} (blemish {})", err(&healed), err(&img));
    }

    fn stripes(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            let s = if (x / 4) % 2 == 0 { 170 } else { 60 };
            Rgba([s, (40 + y * 160 / h) as u8, (x * 255 / w) as u8, 255])
        })
    }

    fn hole_error(w: u32, h: u32, hole: Rect) -> (f32, f32) {
        let orig = stripes(w, h);
        let mask = crate::selection::rect(w, h, hole);
        let mut img = orig.clone();
        let r = content_aware_fill(&mut img, &mask);
        assert_eq!(r, hole);
        for (x, y, p) in img.enumerate_pixels() {
            if mask.get_pixel(x, y).0[0] <= 127 {
                assert_eq!(p, orig.get_pixel(x, y), "changed ({x},{y}) outside the mask");
            }
        }
        // flat fill baseline: the mean colour of a ring around the hole
        let ring = Rect::new(hole.x - 4, hole.y - 4, hole.w + 8, hole.h + 8);
        let (mut sum, mut n) = ([0f32; 3], 0.0);
        for y in ring.y..ring.bottom() {
            for x in ring.x..ring.right() {
                if mask.get_pixel(x, y).0[0] == 0 {
                    let p = orig.get_pixel(x, y).0;
                    for c in 0..3 {
                        sum[c] += p[c] as f32;
                    }
                    n += 1.0;
                }
            }
        }
        let flat = sum.map(|v| v / n);
        let (mut e_fill, mut e_flat) = (0.0, 0.0);
        for y in hole.y..hole.bottom() {
            for x in hole.x..hole.right() {
                let (a, o) = (img.get_pixel(x, y).0, orig.get_pixel(x, y).0);
                for c in 0..3 {
                    e_fill += (a[c] as f32 - o[c] as f32).abs();
                    e_flat += (flat[c] - o[c] as f32).abs();
                }
            }
        }
        let n = (hole.w * hole.h * 3) as f32;
        (e_fill / n, e_flat / n)
    }

    #[test]
    fn content_aware_fill_continues_the_pattern() {
        let (fill, flat) = hole_error(200, 160, Rect::new(80, 60, 40, 40));
        eprintln!("stripes fill {fill} flat {flat}");
        assert!(fill < flat * 0.35, "fill error {fill} vs flat {flat}");
    }

    #[test]
    fn content_aware_fill_multi_scale_hole() {
        // big enough to go through several pyramid levels
        let (fill, flat) = hole_error(400, 300, Rect::new(160, 110, 90, 70));
        eprintln!("multi-scale fill {fill} flat {flat}");
        assert!(fill < flat * 0.5, "fill error {fill} vs flat {flat}");
    }

    #[test]
    fn content_aware_fill_empty_mask_does_nothing() {
        let mut img = stripes(50, 50);
        let orig = img.clone();
        assert!(content_aware_fill(&mut img, &GrayImage::new(50, 50)).is_empty());
        assert!(img == orig);
    }

    #[test]
    fn settings_round_trip_through_serde() {
        for k in all_kinds() {
            let s = serde_json::to_string(&k).unwrap();
            assert_eq!(serde_json::from_str::<RetouchKind>(&s).unwrap(), k);
        }
        assert_eq!(RetouchKind::default(), RetouchKind::dodge());
        assert_eq!(Range::default(), Range::Midtones);
    }

    #[test]
    #[ignore]
    fn timing_content_aware_fill_24mp() {
        let (w, h) = (6000, 4000);
        let mut img = RgbaImage::from_fn(w, h, |x, y| {
            let s = if (x / 7) % 2 == 0 { 40 } else { 0 };
            Rgba([(100 + s + (x % 50)) as u8, (y % 200) as u8, ((x + y) % 256) as u8, 255])
        });
        let mask = crate::selection::rect(w, h, Rect::new(2800, 1800, 300, 300));
        let t = std::time::Instant::now();
        let r = content_aware_fill(&mut img, &mask);
        let el = t.elapsed();
        eprintln!("content_aware_fill 6000x4000, 300x300 hole: {el:?}");
        assert_eq!(r, Rect::new(2800, 1800, 300, 300));

        // and a big brush stroke on the same image
        let before = Arc::new(img.clone());
        for kind in [RetouchKind::dodge(), RetouchKind::sponge(), RetouchKind::smudge(), RetouchKind::blur(), RetouchKind::sharpen()] {
            let mut s = RetouchStroke::begin(kind.clone(), 300.0, 0.5, 0.15, &before, None);
            let t = std::time::Instant::now();
            for i in 0..=20 {
                s.to(&mut img, 1000.0 + i as f32 * 50.0, 2000.0, 1.0);
            }
            eprintln!("{kind:?}: 1000 px stroke with a 300 px brush: {:?}", t.elapsed());
        }
        let mut s = RetouchStroke::begin(RetouchKind::SpotHeal, 60.0, 0.5, 0.15, &before, None);
        let t = std::time::Instant::now();
        s.to(&mut img, 3000.0, 1000.0, 1.0);
        s.to(&mut img, 3040.0, 1000.0, 1.0);
        s.finish(&mut img);
        eprintln!("spot heal 60 px brush, 40 px drag: {:?}", t.elapsed());
        assert!(el.as_secs_f32() < 5.0);
    }
}
