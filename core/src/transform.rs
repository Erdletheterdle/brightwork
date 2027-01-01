//! Whole-document geometry: resize, canvas size, crop, rotate and flip. Layers, layer masks and the
//! selection all move together.

use crate::document::{check_size, DocError, Document, Rect};
use image::imageops::{self, FilterType};
use image::{GrayImage, ImageBuffer, Luma, Rgba, Rgba32FImage, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resample {
    Nearest,
    Bilinear,
    Bicubic,
    #[default]
    Lanczos,
}

impl Resample {
    pub const ALL: [Resample; 4] = [Resample::Lanczos, Resample::Bicubic, Resample::Bilinear, Resample::Nearest];
    pub fn name(self) -> &'static str {
        match self {
            Resample::Nearest => "Nearest neighbour (hard edges)",
            Resample::Bilinear => "Bilinear",
            Resample::Bicubic => "Bicubic",
            Resample::Lanczos => "Lanczos (sharpest)",
        }
    }
    fn filter(self) -> FilterType {
        match self {
            Resample::Nearest => FilterType::Nearest,
            Resample::Bilinear => FilterType::Triangle,
            Resample::Bicubic => FilterType::CatmullRom,
            Resample::Lanczos => FilterType::Lanczos3,
        }
    }
}

/// Resize an RGBA image in linear light with premultiplied alpha (no dark fringes, no colour halos).
pub fn resize_rgba(img: &RgbaImage, w: u32, h: u32, how: Resample) -> RgbaImage {
    if how == Resample::Nearest {
        return imageops::resize(img, w, h, FilterType::Nearest);
    }
    let (sw, sh) = img.dimensions();
    let mut lin = Rgba32FImage::new(sw, sh);
    lin.as_mut().par_chunks_mut(4).zip(img.as_raw().par_chunks(4)).for_each(|(o, p)| {
        let a = p[3] as f32 / 255.0;
        o[0] = crate::color::to_linear(p[0]) * a;
        o[1] = crate::color::to_linear(p[1]) * a;
        o[2] = crate::color::to_linear(p[2]) * a;
        o[3] = a;
    });
    let big = imageops::resize(&lin, w, h, how.filter());
    let mut out = RgbaImage::new(w, h);
    out.as_mut().par_chunks_mut(4).zip(big.as_raw().par_chunks(4)).for_each(|(o, p)| {
        let a = p[3].clamp(0.0, 1.0);
        if a <= 1.0 / 512.0 {
            o.copy_from_slice(&[0, 0, 0, 0]);
            return;
        }
        o[0] = crate::color::to_srgb(p[0] / a);
        o[1] = crate::color::to_srgb(p[1] / a);
        o[2] = crate::color::to_srgb(p[2] / a);
        o[3] = (a * 255.0).round() as u8;
    });
    out
}

fn resize_gray(m: &GrayImage, w: u32, h: u32) -> GrayImage {
    imageops::resize(m, w, h, FilterType::Triangle)
}

fn resize_pixels(doc: &mut Document, w: u32, h: u32, how: Resample) -> Result<(), DocError> {
    check_size(w, h)?;
    let (sx, sy) = (w as f32 / doc.width as f32, h as f32 / doc.height as f32);
    for l in &mut doc.layers {
        if l.map_text(|(x, y)| (x * sx, y * sy), ((sx - sy).abs() < 0.01 * sx.max(sy)).then_some(sx), w, h) || l.map_vector(|(x, y)| (x * sx, y * sy), (sx * sy).sqrt(), w, h) {
        } else if !l.no_pixels() {
            l.pixels = Arc::new(resize_rgba(&l.pixels, w, h, how));
        }
        if let Some(m) = &l.mask {
            l.mask = Some(Arc::new(resize_gray(m, w, h)));
        }
    }
    doc.selection = doc.selection.as_ref().map(|s| Arc::new(resize_gray(s, w, h)));
    doc.width = w;
    doc.height = h;
    Ok(())
}

/// Where the old image sits on a bigger or smaller canvas: 0 = left/top, 1 = centre, 2 = right/bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor(pub u8, pub u8);

impl Default for Anchor {
    fn default() -> Self {
        Anchor(1, 1)
    }
}

/// Change the canvas without scaling. New area of the bottom layer is filled with `fill`; other layers get transparency.
fn canvas_size_pixels(doc: &mut Document, w: u32, h: u32, anchor: Anchor, fill: [u8; 4]) -> Result<(), DocError> {
    check_size(w, h)?;
    let off = |old: u32, new: u32, a: u8| -> i64 {
        match a {
            0 => 0,
            1 => (new as i64 - old as i64) / 2,
            _ => new as i64 - old as i64,
        }
    };
    let (dx, dy) = (off(doc.width, w, anchor.0), off(doc.height, h, anchor.1));
    for (i, l) in doc.layers.iter_mut().enumerate() {
        if l.map_text(|(x, y)| (x + dx as f32, y + dy as f32), Some(1.0), w, h) || l.map_vector(|(x, y)| (x + dx as f32, y + dy as f32), 1.0, w, h) {
        } else if !l.no_pixels() {
            let bg = if i == 0 { fill } else { [0, 0, 0, 0] };
            let mut out = RgbaImage::from_pixel(w, h, Rgba(bg));
            imageops::replace(&mut out, l.pixels.as_ref(), dx, dy);
            l.pixels = Arc::new(out);
        }
        if let Some(m) = &l.mask {
            let mut out = GrayImage::from_pixel(w, h, Luma([255]));
            imageops::replace(&mut out, m.as_ref(), dx, dy);
            l.mask = Some(Arc::new(out));
        }
    }
    if let Some(s) = &doc.selection {
        let mut out = GrayImage::new(w, h);
        imageops::replace(&mut out, s.as_ref(), dx, dy);
        doc.selection = Some(Arc::new(out));
    }
    doc.width = w;
    doc.height = h;
    Ok(())
}

fn crop_pixels(doc: &mut Document, r: Rect) -> Result<(), DocError> {
    let r = r.intersect(&doc.bounds());
    check_size(r.w, r.h)?;
    for l in &mut doc.layers {
        if l.map_text(|(x, y)| (x - r.x as f32, y - r.y as f32), Some(1.0), r.w, r.h) || l.map_vector(|(x, y)| (x - r.x as f32, y - r.y as f32), 1.0, r.w, r.h) {
        } else if !l.no_pixels() {
            l.pixels = Arc::new(imageops::crop_imm(l.pixels.as_ref(), r.x, r.y, r.w, r.h).to_image());
        }
        if let Some(m) = &l.mask {
            l.mask = Some(Arc::new(imageops::crop_imm(m.as_ref(), r.x, r.y, r.w, r.h).to_image()));
        }
    }
    doc.selection = None;
    doc.width = r.w;
    doc.height = r.h;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    Cw90,
    Ccw90,
    Half,
    FlipH,
    FlipV,
}

fn turn_buf<P: image::Pixel + 'static>(img: &ImageBuffer<P, Vec<P::Subpixel>>, t: Turn) -> ImageBuffer<P, Vec<P::Subpixel>> {
    match t {
        Turn::Cw90 => imageops::rotate90(img),
        Turn::Ccw90 => imageops::rotate270(img),
        Turn::Half => imageops::rotate180(img),
        Turn::FlipH => imageops::flip_horizontal(img),
        Turn::FlipV => imageops::flip_vertical(img),
    }
}

/// Where a point goes when a w×h picture is turned or flipped.
fn turn_point(t: Turn, w: f32, h: f32) -> impl Fn((f32, f32)) -> (f32, f32) {
    move |(x, y)| match t {
        Turn::Cw90 => (h - y, x),
        Turn::Ccw90 => (y, w - x),
        Turn::Half => (w - x, h - y),
        Turn::FlipH => (w - x, y),
        Turn::FlipV => (x, h - y),
    }
}

fn turn_pixels(doc: &mut Document, t: Turn) {
    let (w0, h0) = (doc.width as f32, doc.height as f32);
    let (nw, nh) = if matches!(t, Turn::Cw90 | Turn::Ccw90) { (doc.height, doc.width) } else { (doc.width, doc.height) };
    for l in &mut doc.layers {
        l.map_text(|p| p, None, nw, nh); // turned text becomes pixels
        if l.map_vector(turn_point(t, w0, h0), 1.0, nw, nh) {
        } else if !l.no_pixels() {
            l.pixels = Arc::new(turn_buf(l.pixels.as_ref(), t));
        }
        if let Some(m) = &l.mask {
            l.mask = Some(Arc::new(turn_buf(m.as_ref(), t)));
        }
    }
    doc.selection = doc.selection.as_ref().map(|s| Arc::new(turn_buf(s.as_ref(), t)));
    if matches!(t, Turn::Cw90 | Turn::Ccw90) {
        std::mem::swap(&mut doc.width, &mut doc.height);
    }
}

/// Flip or rotate only the active layer (keeps the canvas size; for 90° turns the layer is re-centred).
pub fn turn_layer(doc: &mut Document, t: Turn) {
    // a group turns every layer inside it
    let (b, active) = (doc.block(doc.active), doc.active);
    if b.start() != b.end() {
        for i in b {
            doc.active = i;
            turn_one(doc, t);
        }
        doc.active = active;
        return;
    }
    turn_one(doc, t);
}

fn turn_one(doc: &mut Document, t: Turn) {
    let (w, h) = (doc.width, doc.height);
    let l = doc.active_layer_mut();
    if l.no_pixels() {
        return;
    }
    l.map_text(|p| p, None, w, h);
    if l.vector.is_some() {
        // turn about the canvas centre, then re-centre like the pixels below
        let (fw, fh) = (w as f32, h as f32);
        let turned_size = if matches!(t, Turn::Cw90 | Turn::Ccw90) { (fh, fw) } else { (fw, fh) };
        let (dx, dy) = ((fw - turned_size.0) / 2.0, (fh - turned_size.1) / 2.0);
        let tp = turn_point(t, fw, fh);
        l.map_vector(|p| { let q = tp(p); (q.0 + dx, q.1 + dy) }, 1.0, w, h);
        return;
    }
    let turned = turn_buf(l.pixels.as_ref(), t);
    if turned.dimensions() == (w, h) {
        l.pixels = Arc::new(turned);
    } else {
        let mut out = RgbaImage::new(w, h);
        let dx = (w as i64 - turned.width() as i64) / 2;
        let dy = (h as i64 - turned.height() as i64) / 2;
        imageops::replace(&mut out, &turned, dx, dy);
        l.pixels = Arc::new(out);
    }
}

/// Bilinear sample of a straight-alpha image, premultiplied internally; outside is transparent.
fn sample(img: &RgbaImage, x: f32, y: f32) -> [f32; 4] {
    let (w, h) = (img.width() as i64, img.height() as i64);
    let (x0, y0) = (x.floor() as i64, y.floor() as i64);
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let mut acc = [0f32; 4];
    for (dx, dy, wt) in [(0, 0, (1.0 - fx) * (1.0 - fy)), (1, 0, fx * (1.0 - fy)), (0, 1, (1.0 - fx) * fy), (1, 1, fx * fy)] {
        let (sx, sy) = (x0 + dx, y0 + dy);
        if sx < 0 || sy < 0 || sx >= w || sy >= h || wt == 0.0 {
            continue;
        }
        let p = img.get_pixel(sx as u32, sy as u32).0;
        let a = p[3] as f32 / 255.0 * wt;
        acc[0] += p[0] as f32 * a;
        acc[1] += p[1] as f32 * a;
        acc[2] += p[2] as f32 * a;
        acc[3] += a;
    }
    acc
}

fn rotate_rgba(img: &RgbaImage, degrees: f32, w: u32, h: u32, fill: Option<[u8; 4]>) -> RgbaImage {
    let (s, c) = degrees.to_radians().sin_cos();
    let (scx, scy) = (img.width() as f32 / 2.0, img.height() as f32 / 2.0);
    let (dcx, dcy) = (w as f32 / 2.0, h as f32 / 2.0);
    let mut out = RgbaImage::new(w, h);
    out.as_mut().par_chunks_mut(w as usize * 4).enumerate().for_each(|(y, row)| {
        for x in 0..w as usize {
            let (px, py) = (x as f32 + 0.5 - dcx, y as f32 + 0.5 - dcy);
            // inverse rotation back into the source
            let sx = c * px + s * py + scx - 0.5;
            let sy = -s * px + c * py + scy - 0.5;
            let a = sample(img, sx, sy);
            let mut p = if a[3] > 0.0 {
                [(a[0] / a[3]).round() as u8, (a[1] / a[3]).round() as u8, (a[2] / a[3]).round() as u8, (a[3] * 255.0).round() as u8]
            } else {
                [0, 0, 0, 0]
            };
            if let Some(f) = fill {
                p = crate::blend::composite_pixel(f, p, 1.0, crate::blend::BlendMode::Normal);
            }
            row[x * 4..x * 4 + 4].copy_from_slice(&p);
        }
    });
    out
}

/// Rotate the whole document by any angle (clockwise, degrees). With `expand` the canvas grows to fit;
/// the bottom layer's uncovered corners get `fill`.
fn rotate_pixels(doc: &mut Document, degrees: f32, expand: bool, fill: [u8; 4]) -> Result<(), DocError> {
    let (w0, h0) = (doc.width as f32, doc.height as f32);
    let (s, c) = degrees.to_radians().sin_cos();
    let (w, h) = if expand {
        ((w0 * c.abs() + h0 * s.abs()).round() as u32, (w0 * s.abs() + h0 * c.abs()).round() as u32)
    } else {
        (doc.width, doc.height)
    };
    check_size(w, h)?;
    let (scx, scy, dcx, dcy) = (w0 / 2.0, h0 / 2.0, w as f32 / 2.0, h as f32 / 2.0);
    for (i, l) in doc.layers.iter_mut().enumerate() {
        l.map_text(|p| p, None, w, h);
        if l.map_vector(|(x, y)| (c * (x - scx) - s * (y - scy) + dcx, s * (x - scx) + c * (y - scy) + dcy), 1.0, w, h) {
        } else if !l.no_pixels() {
            l.pixels = Arc::new(rotate_rgba(&l.pixels, degrees, w, h, (i == 0).then_some(fill)));
        }
        l.mask = None;
    }
    doc.selection = None;
    doc.width = w;
    doc.height = h;
    Ok(())
}

/// Move the active layer's pixels by (dx, dy); what moves off the canvas is lost.
/// A group moves everything inside it.
pub fn offset_layer(doc: &mut Document, dx: i64, dy: i64) {
    let b = doc.block(doc.active);
    let active = doc.active;
    for i in b {
        if !doc.layers[i].is_group {
            doc.active = i;
            offset_one(doc, dx, dy);
        }
    }
    doc.active = active;
}

fn offset_one(doc: &mut Document, dx: i64, dy: i64) {
    let (w, h) = (doc.width, doc.height);
    let l = doc.active_layer_mut();
    if l.no_pixels() || l.map_text(|(x, y)| (x + dx as f32, y + dy as f32), Some(1.0), w, h) || l.map_vector(|(x, y)| (x + dx as f32, y + dy as f32), 1.0, w, h) {
        return;
    }
    let mut out = RgbaImage::new(w, h);
    imageops::replace(&mut out, l.pixels.as_ref(), dx, dy);
    l.pixels = Arc::new(out);
}

/// Where free-transformed content goes: scaled about its centre, rotated, and centred at (cx, cy).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub cx: f32,
    pub cy: f32,
    pub sx: f32,
    pub sy: f32,
    pub angle_deg: f32,
}

impl Placement {
    /// Content left exactly where it is.
    pub fn identity(from: Rect) -> Self {
        Placement { cx: from.x as f32 + from.w as f32 / 2.0, cy: from.y as f32 + from.h as f32 / 2.0, sx: 1.0, sy: 1.0, angle_deg: 0.0 }
    }

    /// The four corners of `from` after placement (top-left, top-right, bottom-right, bottom-left), canvas coordinates.
    pub fn corners(&self, from: Rect) -> [(f32, f32); 4] {
        let (hw, hh) = (from.w as f32 / 2.0 * self.sx, from.h as f32 / 2.0 * self.sy);
        let (s, c) = self.angle_deg.to_radians().sin_cos();
        [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)].map(|(x, y)| (self.cx + x * c - y * s, self.cy + x * s + y * c))
    }

    /// Where a canvas point inside `from` ends up.
    pub fn map(&self, from: Rect, (x, y): (f32, f32)) -> (f32, f32) {
        let (fcx, fcy) = (from.x as f32 + from.w as f32 / 2.0, from.y as f32 + from.h as f32 / 2.0);
        let (lx, ly) = ((x - fcx) * self.sx, (y - fcy) * self.sy);
        let (s, c) = self.angle_deg.to_radians().sin_cos();
        (self.cx + lx * c - ly * s, self.cy + lx * s + ly * c)
    }

    pub fn is_identity(&self, from: Rect) -> bool {
        let i = Placement::identity(from);
        (self.cx - i.cx).abs() < 0.01 && (self.cy - i.cy).abs() < 0.01 && (self.sx - 1.0).abs() < 1e-4 && (self.sy - 1.0).abs() < 1e-4 && self.angle_deg.abs() < 1e-3
    }
}

// --- whole-picture changes, with the guides carried along --------------------------------------

/// Move every guide with `f` (a point on the old canvas → the new canvas); ones that end up
/// off the picture go.
use crate::document::Guide;
fn map_guides(doc: &mut Document, f: impl Fn((f32, f32)) -> (f32, f32)) {
    let (w, h) = (doc.width as f32, doc.height as f32);
    doc.guides = std::mem::take(&mut doc.guides)
        .into_iter()
        .filter_map(|g| {
            // two points on the guide, mapped: if their x stays equal the guide is (now) vertical
            let (a, b) = if g.vertical { ((g.at, 0.0), (g.at, 100.0)) } else { ((0.0, g.at), (100.0, g.at)) };
            let (a, b) = (f(a), f(b));
            let g = if (a.0 - b.0).abs() < 1e-3 { Guide { vertical: true, at: a.0 } } else { Guide { vertical: false, at: a.1 } };
            (g.at.is_finite() && g.at >= 0.0 && g.at <= if g.vertical { w } else { h }).then_some(g)
        })
        .collect();
}

pub fn resize(doc: &mut Document, w: u32, h: u32, how: Resample) -> Result<(), DocError> {
    let (sx, sy) = (w as f32 / doc.width as f32, h as f32 / doc.height as f32);
    resize_pixels(doc, w, h, how)?;
    map_guides(doc, |(x, y)| (x * sx, y * sy));
    Ok(())
}

pub fn canvas_size(doc: &mut Document, w: u32, h: u32, anchor: Anchor, fill: [u8; 4]) -> Result<(), DocError> {
    let (w0, h0) = (doc.width, doc.height);
    canvas_size_pixels(doc, w, h, anchor, fill)?;
    let off = |old: u32, new: u32, a: u8| -> f32 {
        match a {
            0 => 0.0,
            1 => ((new as i64 - old as i64) / 2) as f32,
            _ => (new as i64 - old as i64) as f32,
        }
    };
    let (dx, dy) = (off(w0, w, anchor.0), off(h0, h, anchor.1));
    map_guides(doc, |(x, y)| (x + dx, y + dy));
    Ok(())
}

pub fn crop(doc: &mut Document, r: Rect) -> Result<(), DocError> {
    let r2 = r.intersect(&doc.bounds());
    crop_pixels(doc, r)?;
    map_guides(doc, |(x, y)| (x - r2.x as f32, y - r2.y as f32));
    Ok(())
}

pub fn turn(doc: &mut Document, t: Turn) {
    let (w0, h0) = (doc.width as f32, doc.height as f32);
    turn_pixels(doc, t);
    let f = turn_point(t, w0, h0);
    map_guides(doc, f);
}

/// Rotating by any angle: the guides no longer line up with anything, so they go.
pub fn rotate(doc: &mut Document, degrees: f32, expand: bool, fill: [u8; 4]) -> Result<(), DocError> {
    rotate_pixels(doc, degrees, expand, fill)?;
    doc.guides.clear();
    Ok(())
}

/// Which edge or centre to line a layer up with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignTo {
    Left,
    HCentre,
    Right,
    Top,
    VCentre,
    Bottom,
}

impl AlignTo {
    pub const ALL: [AlignTo; 6] = [AlignTo::Left, AlignTo::HCentre, AlignTo::Right, AlignTo::Top, AlignTo::VCentre, AlignTo::Bottom];
    pub fn name(self) -> &'static str {
        match self {
            AlignTo::Left => "Left edges",
            AlignTo::HCentre => "Centres across",
            AlignTo::Right => "Right edges",
            AlignTo::Top => "Top edges",
            AlignTo::VCentre => "Centres up and down",
            AlignTo::Bottom => "Bottom edges",
        }
    }
}

/// What layer `i` shows (a group: everything inside), as a box.
pub fn shown_bounds(doc: &Document, i: usize) -> Option<Rect> {
    doc.block(i)
        .filter(|&j| !doc.layers[j].no_pixels())
        .filter_map(|j| {
            let l = &doc.layers[j];
            content_bounds(&l.pixels, l.mask.as_deref().filter(|_| l.mask_enabled))
        })
        .reduce(|a, b| a.union(&b))
}

/// Move every picked layer (or just the active one) by (dx, dy).
pub fn offset_picked(doc: &mut Document, dx: i64, dy: i64) {
    let a = doc.active;
    for i in doc.picks() {
        doc.active = i;
        offset_layer(doc, dx, dy);
    }
    doc.active = a;
}

/// Line the picked layers up with the selection; with nothing selected, several picked layers line
/// up with each other (the box around them all) and a single one with the canvas.
pub fn align_layer(doc: &mut Document, to: AlignTo) -> bool {
    let picks = doc.picks();
    let target = doc.selection.as_deref().and_then(crate::selection::bounds).or_else(|| {
        (picks.len() > 1).then(|| picks.iter().filter_map(|&i| shown_bounds(doc, i)).reduce(|a, b| a.union(&b))).flatten()
    });
    let target = target.unwrap_or(doc.bounds());
    let a = doc.active;
    let mut moved = false;
    for i in picks {
        doc.active = i;
        moved |= align_one(doc, to, target);
    }
    doc.active = a;
    moved
}

fn align_one(doc: &mut Document, to: AlignTo, target: Rect) -> bool {
    let Some(b) = shown_bounds(doc, doc.active) else { return false };
    let (tx, ty, tw, th) = (target.x as i64, target.y as i64, target.w as i64, target.h as i64);
    let (bx, by, bw, bh) = (b.x as i64, b.y as i64, b.w as i64, b.h as i64);
    let (dx, dy) = match to {
        AlignTo::Left => (tx - bx, 0),
        AlignTo::HCentre => ((tx + tw / 2) - (bx + bw / 2), 0),
        AlignTo::Right => ((tx + tw) - (bx + bw), 0),
        AlignTo::Top => (0, ty - by),
        AlignTo::VCentre => (0, (ty + th / 2) - (by + bh / 2)),
        AlignTo::Bottom => (0, (ty + th) - (by + bh)),
    };
    if dx == 0 && dy == 0 {
        return false;
    }
    offset_layer(doc, dx, dy);
    true
}

/// Space out the picked layers (or, with one picked, the layers inside the active group or the
/// group the active layer is in) evenly, left to right or top to bottom. The outermost two stay put.
/// Needs three or more.
pub fn distribute(doc: &mut Document, across: bool) -> Result<bool, String> {
    let a = doc.active;
    let picks = doc.picks();
    let members: Vec<usize> = if picks.len() > 1 {
        picks
    } else {
        let gid = if doc.layers[a].is_group { doc.layers[a].id } else { doc.layers[a].parent.ok_or("Pick three or more layers (Ctrl-click them), or a group, to space out.")? };
        (0..doc.layers.len()).filter(|&i| doc.layers[i].parent == Some(gid)).collect()
    };
    let mut items: Vec<(u64, f32)> = members
        .into_iter()
        .filter_map(|i| {
            let b = shown_bounds(doc, i)?;
            Some((doc.layers[i].id, if across { b.x as f32 + b.w as f32 / 2.0 } else { b.y as f32 + b.h as f32 / 2.0 }))
        })
        .collect();
    if items.len() < 3 {
        return Err("Spacing out needs three or more layers with something on them.".into());
    }
    items.sort_by(|p, q| p.1.total_cmp(&q.1));
    let (first, last) = (items[0].1, items[items.len() - 1].1);
    let step = (last - first) / (items.len() - 1) as f32;
    let mut moved = false;
    for (k, (id, c)) in items.iter().enumerate() {
        let d = (first + step * k as f32 - c).round() as i64;
        if d == 0 {
            continue;
        }
        let Some(i) = doc.layers.iter().position(|l| l.id == *id) else { continue };
        doc.active = i;
        if across { offset_layer(doc, d, 0) } else { offset_layer(doc, 0, d) }
        moved = true;
    }
    doc.active = a;
    Ok(moved)
}

/// Bounding box of the pixels that aren't fully transparent (weighted by `mask` when given).
pub fn content_bounds(img: &RgbaImage, mask: Option<&GrayImage>) -> Option<Rect> {
    let (w, h) = img.dimensions();
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for y in 0..h {
        for x in 0..w {
            let a = img.as_raw()[((y * w + x) * 4 + 3) as usize];
            let m = mask.map_or(255, |m| m.as_raw()[(y * w + x) as usize]);
            if a > 0 && m > 0 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    (x0 != u32::MAX).then(|| Rect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1))
}

/// Draw `src` (the `from` part of it) onto a new w×h transparent image at placement `p`.
/// Shrinking by more than half is pre-scaled with Lanczos first so it doesn't alias.
pub fn place(src: &RgbaImage, from: Rect, p: &Placement, w: u32, h: u32) -> RgbaImage {
    let mut piece = imageops::crop_imm(src, from.x, from.y, from.w, from.h).to_image();
    let (mut sx, mut sy) = (p.sx, p.sy);
    let (fw, fh) = (from.w as f32, from.h as f32);
    if sx.abs() < 0.5 || sy.abs() < 0.5 {
        let nw = ((fw * sx.abs().min(1.0) * 2.0).round() as u32).clamp(1, from.w);
        let nh = ((fh * sy.abs().min(1.0) * 2.0).round() as u32).clamp(1, from.h);
        piece = resize_rgba(&piece, nw, nh, Resample::Lanczos);
        sx *= fw / nw as f32;
        sy *= fh / nh as f32;
    }
    let (pw, ph) = (piece.width() as f32, piece.height() as f32);
    let (s, c) = p.angle_deg.to_radians().sin_cos();
    let mut out = RgbaImage::new(w, h);
    out.as_mut().par_chunks_mut(w as usize * 4).enumerate().for_each(|(y, row)| {
        for x in 0..w as usize {
            let (dx, dy) = (x as f32 + 0.5 - p.cx, y as f32 + 0.5 - p.cy);
            // undo rotation, then scale
            let (rx, ry) = (c * dx + s * dy, -s * dx + c * dy);
            let (u, v) = (rx / sx + pw / 2.0 - 0.5, ry / sy + ph / 2.0 - 0.5);
            if u < -1.0 || v < -1.0 || u > pw || v > ph {
                continue;
            }
            let a = sample(&piece, u, v);
            if a[3] > 0.0 {
                row[x * 4..x * 4 + 4].copy_from_slice(&[(a[0] / a[3]).round() as u8, (a[1] / a[3]).round() as u8, (a[2] / a[3]).round() as u8, (a[3] * 255.0).round() as u8]);
            }
        }
    });
    out
}

/// Split the active layer into what moves (inside the selection, or everything) and what stays.
pub fn lift(pixels: &RgbaImage, selection: Option<&GrayImage>) -> (RgbaImage, RgbaImage) {
    match selection {
        None => (pixels.clone(), RgbaImage::new(pixels.width(), pixels.height())),
        Some(sel) => {
            let mut moving = pixels.clone();
            let mut rest = pixels.clone();
            for ((m, r), s) in moving.pixels_mut().zip(rest.pixels_mut()).zip(sel.as_raw()) {
                m.0[3] = ((m.0[3] as u32 * *s as u32 + 127) / 255) as u8;
                r.0[3] = ((r.0[3] as u32 * (255 - *s) as u32 + 127) / 255) as u8;
            }
            (moving, rest)
        }
    }
}

/// Free transform of the active layer (inside the selection, if any): move, scale and rotate.
pub fn free_transform(doc: &mut Document, from: Rect, p: &Placement) {
    let (w, h) = (doc.width, doc.height);
    let sel = doc.selection.clone();
    let l = doc.active_layer_mut();
    if l.no_pixels() {
        return;
    }
    // a whole vector layer transforms its shapes (stays sharp); with a selection it becomes pixels
    let even = p.angle_deg.abs() < 0.01 && p.sx > 0.0 && (p.sx - p.sy).abs() < 0.01 * p.sx;
    if sel.is_none() && l.map_text(|q| p.map(from, q), even.then_some(p.sx), w, h) {
        return;
    }
    if sel.is_none() && l.map_vector(|q| p.map(from, q), (p.sx.abs() * p.sy.abs()).sqrt(), w, h) {
        return;
    }
    l.vector = None;
    l.text = None;
    let (moving, mut rest) = lift(&l.pixels, sel.as_deref());
    let placed = place(&moving, from, p, w, h);
    for (r, t) in rest.pixels_mut().zip(placed.pixels()) {
        r.0 = crate::blend::composite_pixel(r.0, t.0, 1.0, crate::blend::BlendMode::Normal);
    }
    l.pixels = Arc::new(rest);
    // a selection moves with what it selected
    if let Some(s) = sel {
        let as_rgba = RgbaImage::from_fn(w, h, |x, y| Rgba([255, 255, 255, s.get_pixel(x, y).0[0]]));
        let moved = place(&as_rgba, from, p, w, h);
        doc.selection = Some(Arc::new(GrayImage::from_fn(w, h, |x, y| Luma([moved.get_pixel(x, y).0[3]]))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guides_follow_the_picture() {
        use crate::document::Guide;
        let mut d = Document::new(100, 50, [0, 0, 0, 255]).unwrap();
        d.guides = vec![Guide { vertical: true, at: 30.0 }, Guide { vertical: false, at: 10.0 }];
        resize(&mut d, 200, 100, Resample::Bilinear).unwrap();
        assert_eq!(d.guides, [Guide { vertical: true, at: 60.0 }, Guide { vertical: false, at: 20.0 }]);
        crop(&mut d, Rect::new(50, 0, 150, 100)).unwrap();
        assert_eq!(d.guides[0], Guide { vertical: true, at: 10.0 });
        turn(&mut d, Turn::Cw90); // 150×100 → 100×150; x=10 becomes a horizontal guide
        assert!(d.guides.iter().any(|g| !g.vertical && (g.at - 10.0).abs() < 1e-3), "{:?}", d.guides);
        crop(&mut d, Rect::new(0, 50, 100, 100)).unwrap(); // that guide is now off the picture
        assert!(d.guides.iter().all(|g| g.vertical || g.at >= 0.0));
        assert_eq!(d.guides.iter().filter(|g| !g.vertical).count(), 0);
        rotate(&mut d, 10.0, true, [0; 4]).unwrap();
        assert!(d.guides.is_empty());
    }

    #[test]
    fn align_and_distribute_picked_layers() {
        use crate::Layer;
        let mut doc = Document::new(100, 40, [0, 0, 0, 0]).unwrap();
        let blob = |x: u32, y: u32| {
            let mut img = RgbaImage::new(100, 40);
            for dy in 0..4 {
                for dx in 0..4 {
                    img.put_pixel(x + dx, y + dy, image::Rgba([255, 0, 0, 255]));
                }
            }
            Layer::new("blob", img)
        };
        for (x, y) in [(10, 5), (30, 20), (80, 12)] {
            doc.add_layer(blob(x, y));
        }
        doc.pick_only(1);
        doc.pick_range(3);
        // with nothing selected, several layers line up with each other: top edges to the highest (y 5)
        assert!(align_layer(&mut doc, AlignTo::Top));
        for i in 1..=3 {
            assert_eq!(shown_bounds(&doc, i).unwrap().y, 5, "layer {i}");
        }
        // right edges to the rightmost (x 84)
        assert!(align_layer(&mut doc, AlignTo::Right));
        for i in 1..=3 {
            assert_eq!(shown_bounds(&doc, i).unwrap().x + 4, 84, "layer {i}");
        }
        // spread three picked layers out (no group needed)
        let mut doc = Document::new(100, 40, [0, 0, 0, 0]).unwrap();
        for (x, y) in [(10, 5), (20, 5), (80, 5)] {
            doc.add_layer(blob(x, y));
        }
        doc.pick_only(1);
        doc.pick_range(3);
        assert!(distribute(&mut doc, true).unwrap());
        let xs: Vec<u32> = (1..=3).map(|i| shown_bounds(&doc, i).unwrap().x).collect();
        assert_eq!(xs, vec![10, 45, 80]);
        // moving them moves all three
        offset_picked(&mut doc, 0, 10);
        assert!((1..=3).all(|i| shown_bounds(&doc, i).unwrap().y == 15));
    }

    #[test]
    fn align_and_distribute() {
        let mut d = Document::new(100, 50, [0, 0, 0, 0]).unwrap();
        let dot = |x: u32, y: u32| {
            let mut img = RgbaImage::new(100, 50);
            for yy in y..y + 10 {
                for xx in x..x + 10 {
                    img.put_pixel(xx, yy, image::Rgba([255, 0, 0, 255]));
                }
            }
            img
        };
        d.add_layer(crate::Layer::new("a", dot(5, 5)));
        assert!(align_layer(&mut d, AlignTo::Right));
        assert_eq!(shown_bounds(&d, 1).unwrap(), Rect::new(90, 5, 10, 10));
        assert!(align_layer(&mut d, AlignTo::VCentre));
        assert_eq!(shown_bounds(&d, 1).unwrap().y, 20);
        assert!(!align_layer(&mut d, AlignTo::VCentre), "already there");
        // to a selection
        d.selection = Some(std::sync::Arc::new(crate::selection::rect(100, 50, Rect::new(10, 0, 30, 50))));
        assert!(align_layer(&mut d, AlignTo::Left));
        assert_eq!(shown_bounds(&d, 1).unwrap().x, 10);
        d.selection = None;
        // three in a group, unevenly spaced → evenly spaced
        let mut d = Document::new(100, 50, [0, 0, 0, 0]).unwrap();
        d.add_layer(crate::Layer::new("a", dot(0, 0)));
        d.add_layer(crate::Layer::new("b", dot(20, 0)));
        d.add_layer(crate::Layer::new("c", dot(90, 0)));
        d.active = 1;
        d.group_active(); // [bg, a, G, b, c]
        let g = |d: &Document| d.layers.iter().position(|l| l.is_group).unwrap();
        let gi = g(&d);
        assert!(d.move_to(gi + 1, gi, crate::document::DropPlace::Into));
        let gi = g(&d);
        assert!(d.move_to(gi + 1, gi, crate::document::DropPlace::Into));
        assert_eq!(d.layers.len(), 5);
        d.groups_ok().unwrap();
        d.active = d.layers.iter().position(|l| l.is_group).unwrap();
        assert!(distribute(&mut d, true).unwrap());
        let xs: Vec<u32> = (0..d.layers.len()).filter(|&i| !d.layers[i].is_group && i > 0).map(|i| shown_bounds(&d, i).unwrap().x).collect();
        let mut xs = xs;
        xs.sort();
        assert_eq!(xs, [0, 45, 90]);
    }

    #[test]
    fn vector_layers_stay_vector_through_transforms() {
        use crate::vector::{VShape, VectorLayer};
        let mut d = Document::new(100, 50, [255, 255, 255, 255]).unwrap();
        let sq = VShape::from_polygon(&[(10.0, 10.0), (30.0, 10.0), (30.0, 30.0), (10.0, 30.0)], true);
        d.add_layer(crate::Layer::vector("v", VectorLayer { shapes: vec![sq] }, 100, 50));
        resize(&mut d, 200, 100, Resample::Bilinear).unwrap();
        turn(&mut d, Turn::Cw90);
        crop(&mut d, Rect::new(0, 0, 100, 150)).unwrap();
        let l = &d.layers[1];
        let v = l.vector.as_ref().expect("still a vector layer");
        let b = v.shapes[0].path_bounds().unwrap();
        // the square (10..30 → 20..60 after ×2) turned clockwise on a 200×100 picture: x = 100 - y, y = x
        assert!((b.0 - 40.0).abs() < 0.01 && (b.1 - 20.0).abs() < 0.01 && (b.2 - 80.0).abs() < 0.01 && (b.3 - 60.0).abs() < 0.01, "{b:?}");
        assert_eq!((l.pixels.width(), l.pixels.height()), (100, 150));
        assert_eq!(l.pixels.get_pixel(60, 40).0[3], 255);
        assert_eq!(l.pixels.get_pixel(20, 40).0[3], 0);
        // painting turns it into pixels
        d.layers[1].pixels_mut();
        assert!(d.layers[1].vector.is_none());
    }

    #[test]
    fn text_layers_stay_text_when_moved_or_scaled_evenly() {
        use crate::text::{TextLayer, TextStyle};
        let mut d = Document::new(200, 100, [255, 255, 255, 255]).unwrap();
        let t = TextLayer { text: "Hi".into(), font: None, font_name: "Built-in".into(), style: TextStyle { size: 30.0, ..Default::default() }, x: 10.0, y: 20.0 };
        d.add_layer(crate::Layer::text("Hi", t, 200, 100));
        resize(&mut d, 400, 200, Resample::Bilinear).unwrap();
        crop(&mut d, Rect::new(10, 10, 300, 150)).unwrap();
        let t = d.layers[1].text.as_ref().expect("still text");
        assert_eq!((t.x, t.y, t.style.size), (10.0, 30.0, 60.0));
        assert!(d.layers[1].pixels.pixels().any(|p| p.0[3] > 0));
        // stretching can't keep it as text
        resize(&mut d, 300, 100, Resample::Bilinear).unwrap();
        assert!(d.layers[1].text.is_none());
    }

    #[test]
    fn free_transform_moves_scales_and_rotates() {
        let mut d = Document::new(40, 40, [0, 0, 0, 0]).unwrap();
        for y in 10..20 {
            for x in 10..20 {
                d.layers[0].pixels_mut().put_pixel(x, y, Rgba([255, 0, 0, 255]));
            }
        }
        let from = content_bounds(&d.layers[0].pixels, None).unwrap();
        assert_eq!(from, Rect::new(10, 10, 10, 10));
        let mut p = Placement::identity(from);
        assert!(p.is_identity(from));
        p.cx += 10.0;
        p.sx = 2.0;
        p.sy = 2.0;
        free_transform(&mut d, from, &p);
        let b = content_bounds(&d.layers[0].pixels, None).unwrap();
        assert!((b.x as i32 - 15).abs() <= 1 && (b.w as i32 - 20).abs() <= 2 && (b.y as i32 - 5).abs() <= 1, "{b:?}");
        assert_eq!(d.layers[0].pixels.get_pixel(25, 15).0, [255, 0, 0, 255]);
        assert_eq!(d.layers[0].pixels.get_pixel(12, 12).0[3], 0, "old spot is cleared");
        // a 90° turn of a 20×10 bar gives a 10×20 bar
        let mut d = Document::new(40, 40, [0, 0, 0, 0]).unwrap();
        for y in 15..25 {
            for x in 10..30 {
                d.layers[0].pixels_mut().put_pixel(x, y, Rgba([0, 255, 0, 255]));
            }
        }
        let from = content_bounds(&d.layers[0].pixels, None).unwrap();
        let mut p = Placement::identity(from);
        p.angle_deg = 90.0;
        free_transform(&mut d, from, &p);
        let b = content_bounds(&d.layers[0].pixels, None).unwrap();
        assert!((b.w as i32 - 10).abs() <= 2 && (b.h as i32 - 20).abs() <= 2, "{b:?}");
    }

    #[test]
    fn free_transform_with_selection_only_moves_the_selected_part() {
        let mut d = Document::new(20, 10, [0, 0, 255, 255]).unwrap();
        d.selection = Some(Arc::new(crate::selection::rect(20, 10, Rect::new(0, 0, 5, 10))));
        let from = Rect::new(0, 0, 5, 10);
        let mut p = Placement::identity(from);
        p.cx += 10.0;
        free_transform(&mut d, from, &p);
        assert_eq!(d.layers[0].pixels.get_pixel(2, 5).0[3], 0, "lifted area is now empty");
        assert_eq!(d.layers[0].pixels.get_pixel(12, 5).0, [0, 0, 255, 255]);
        assert_eq!(d.layers[0].pixels.get_pixel(7, 5).0, [0, 0, 255, 255], "unselected part stayed");
        assert_eq!(d.selection.as_ref().unwrap().get_pixel(12, 5).0[0], 255, "the selection moved too");
    }

    fn doc_with_marker() -> Document {
        let mut d = Document::new(4, 2, [0, 0, 0, 255]).unwrap();
        d.layers[0].pixels_mut().put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        d
    }

    #[test]
    fn turns_move_the_marker() {
        let mut d = doc_with_marker();
        turn(&mut d, Turn::Cw90);
        assert_eq!((d.width, d.height), (2, 4));
        assert_eq!(d.layers[0].pixels.get_pixel(1, 0).0, [255, 0, 0, 255]);
        turn(&mut d, Turn::Ccw90);
        assert_eq!(d.layers[0].pixels.get_pixel(0, 0).0, [255, 0, 0, 255]);
        turn(&mut d, Turn::FlipH);
        assert_eq!(d.layers[0].pixels.get_pixel(3, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn crop_and_canvas() {
        let mut d = doc_with_marker();
        canvas_size(&mut d, 6, 4, Anchor(2, 2), [255, 255, 255, 255]).unwrap();
        assert_eq!(d.layers[0].pixels.get_pixel(2, 2).0, [255, 0, 0, 255]);
        assert_eq!(d.layers[0].pixels.get_pixel(0, 0).0, [255, 255, 255, 255]);
        crop(&mut d, Rect::new(2, 2, 2, 1)).unwrap();
        assert_eq!((d.width, d.height), (2, 1));
        assert_eq!(d.layers[0].pixels.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert!(crop(&mut d, Rect::new(10, 10, 5, 5)).is_err());
    }

    #[test]
    fn resize_keeps_flat_colour_and_transparent_edges_clean() {
        let mut img = RgbaImage::from_pixel(10, 10, Rgba([200, 100, 50, 255]));
        let out = resize_rgba(&img, 37, 23, Resample::Lanczos);
        assert!(out.pixels().all(|p| (p.0[0] as i32 - 200).abs() <= 1 && p.0[3] == 255));
        // white opaque next to transparent black must not create grey fringes
        for y in 0..10 {
            for x in 5..10 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            }
            for x in 0..5 {
                img.put_pixel(x, y, Rgba([255, 255, 255, 255]));
            }
        }
        let out = resize_rgba(&img, 7, 7, Resample::Bilinear);
        for p in out.pixels().filter(|p| p.0[3] > 20) {
            assert!(p.0[0] > 250, "{:?}", p.0);
        }
    }

    #[test]
    fn rotate_expands_and_quarter_turn_matches() {
        let mut d = Document::new(100, 50, [10, 20, 30, 255]).unwrap();
        rotate(&mut d, 90.0, true, [0, 0, 0, 0]).unwrap();
        assert_eq!((d.width, d.height), (50, 100));
        assert_eq!(d.layers[0].pixels.get_pixel(25, 50).0, [10, 20, 30, 255]);
        let mut d = Document::new(100, 100, [10, 20, 30, 255]).unwrap();
        rotate(&mut d, 45.0, true, [255, 255, 255, 255]).unwrap();
        assert_eq!(d.width, 141);
        assert_eq!(d.layers[0].pixels.get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert_eq!(d.layers[0].pixels.get_pixel(70, 70).0, [10, 20, 30, 255]);
    }
}
