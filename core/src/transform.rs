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

pub fn resize(doc: &mut Document, w: u32, h: u32, how: Resample) -> Result<(), DocError> {
    check_size(w, h)?;
    for l in &mut doc.layers {
        if !l.is_adjustment() {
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
pub fn canvas_size(doc: &mut Document, w: u32, h: u32, anchor: Anchor, fill: [u8; 4]) -> Result<(), DocError> {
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
        if !l.is_adjustment() {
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

pub fn crop(doc: &mut Document, r: Rect) -> Result<(), DocError> {
    let r = r.intersect(&doc.bounds());
    check_size(r.w, r.h)?;
    for l in &mut doc.layers {
        if !l.is_adjustment() {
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

pub fn turn(doc: &mut Document, t: Turn) {
    for l in &mut doc.layers {
        if !l.is_adjustment() {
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
    let (w, h) = (doc.width, doc.height);
    let l = doc.active_layer_mut();
    if l.is_adjustment() {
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
pub fn rotate(doc: &mut Document, degrees: f32, expand: bool, fill: [u8; 4]) -> Result<(), DocError> {
    let (w0, h0) = (doc.width as f32, doc.height as f32);
    let (s, c) = degrees.to_radians().sin_cos();
    let (w, h) = if expand {
        ((w0 * c.abs() + h0 * s.abs()).round() as u32, (w0 * s.abs() + h0 * c.abs()).round() as u32)
    } else {
        (doc.width, doc.height)
    };
    check_size(w, h)?;
    for (i, l) in doc.layers.iter_mut().enumerate() {
        if !l.is_adjustment() {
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
pub fn offset_layer(doc: &mut Document, dx: i64, dy: i64) {
    let (w, h) = (doc.width, doc.height);
    let l = doc.active_layer_mut();
    if l.is_adjustment() {
        return;
    }
    let mut out = RgbaImage::new(w, h);
    imageops::replace(&mut out, l.pixels.as_ref(), dx, dy);
    l.pixels = Arc::new(out);
}

#[cfg(test)]
mod tests {
    use super::*;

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
