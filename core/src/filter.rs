//! Spatial filters: blurs, sharpening, noise reduction, noise, stylise and local-contrast effects.
//!
//! Every filter takes straight (not premultiplied) sRGB RGBA8. Blurs and resampling run in linear
//! light; when an image has any non-opaque pixel, colour is weighted by alpha so the colour under
//! transparent pixels does not bleed. Alpha itself is left unchanged. Edges clamp (the edge pixel
//! repeats). Parameters are clamped to their documented ranges and non-finite values fall back to
//! the default, so no input panics.

use crate::color::{clamp_u8, luma, to_linear, to_srgb};
use image::{GrayImage, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// Above this sigma the Gaussian is approximated by three box blurs.
const BOX_SWITCH_SIGMA: f32 = 20.0;

// ---------------------------------------------------------------------------------------------
// Shared helpers (crate-visible so `adjust` can reuse them)
// ---------------------------------------------------------------------------------------------

/// Clamp a parameter to `lo..=hi`, replacing NaN and infinities with `default`.
#[inline]
pub(crate) fn sane(v: f32, default: f32, lo: f32, hi: f32) -> f32 {
    if v.is_finite() { v.clamp(lo, hi) } else { default }
}

#[inline]
fn is_empty(img: &RgbaImage) -> bool {
    img.width() == 0 || img.height() == 0
}

/// Mask value at (x, y); pixels outside a (wrongly sized) mask count as unselected.
#[inline]
fn mask_at(mask: &[u8], mw: usize, mh: usize, x: usize, y: usize) -> u32 {
    if x < mw && y < mh { mask[y * mw + x] as u32 } else { 0 }
}

/// Parallel equivalent of `color::apply_mask`: keep `edited` where the mask selects, blend by its
/// strength, and restore `original` elsewhere.
pub(crate) fn blend_mask(original: &RgbaImage, edited: &mut RgbaImage, mask: &GrayImage) {
    if original.dimensions() != edited.dimensions() || is_empty(edited) {
        return;
    }
    let w = edited.width() as usize;
    let (mw, mh) = (mask.width() as usize, mask.height() as usize);
    let m = mask.as_raw();
    let orig = original.as_raw();
    edited.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
        let orow = &orig[y * w * 4..(y + 1) * w * 4];
        for (x, (e, o)) in row.chunks_exact_mut(4).zip(orow.chunks_exact(4)).enumerate() {
            let k = mask_at(m, mw, mh, x, y);
            if k == 255 {
                continue;
            }
            for c in 0..4 {
                e[c] = ((e[c] as u32 * k + o[c] as u32 * (255 - k) + 127) / 255) as u8;
            }
        }
    });
}

/// Run `edit` over the whole image, then restrict the result to `mask`.
fn masked(img: &mut RgbaImage, mask: Option<&GrayImage>, edit: impl FnOnce(&mut RgbaImage)) {
    if is_empty(img) {
        return;
    }
    match mask {
        None => edit(img),
        Some(m) => {
            let original = img.clone();
            edit(img);
            blend_mask(&original, img, m);
        }
    }
}

/// Linear-light float copy of an image. Opaque images use 3 channels (r, g, b); others use 4
/// premultiplied channels (r·a, g·a, b·a, a).
struct Lin {
    buf: Vec<f32>,
    w: usize,
    h: usize,
    ch: usize,
}

fn to_lin(img: &RgbaImage) -> Lin {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let raw = img.as_raw();
    let opaque = raw.par_chunks(4).all(|p| p[3] == 255);
    let ch = if opaque { 3 } else { 4 };
    let mut buf = vec![0f32; w * h * ch];
    buf.par_chunks_mut(w * ch).zip(raw.par_chunks(w * 4)).for_each(|(o, s)| {
        for (op, sp) in o.chunks_exact_mut(ch).zip(s.chunks_exact(4)) {
            if ch == 3 {
                op[0] = to_linear(sp[0]);
                op[1] = to_linear(sp[1]);
                op[2] = to_linear(sp[2]);
            } else {
                let a = sp[3] as f32 / 255.0;
                op[0] = to_linear(sp[0]) * a;
                op[1] = to_linear(sp[1]) * a;
                op[2] = to_linear(sp[2]) * a;
                op[3] = a;
            }
        }
    });
    Lin { buf, w, h, ch }
}

/// Convert one linear (possibly premultiplied) pixel back to sRGB colour bytes.
/// `None` when the pixel's weight is zero (fully transparent neighbourhood): keep the original.
#[inline]
fn lin_px_to_srgb(v: &[f32], ch: usize) -> Option<[u8; 3]> {
    if ch == 3 {
        Some([to_srgb(v[0]), to_srgb(v[1]), to_srgb(v[2])])
    } else if v[3] > 1e-6 {
        let inv = 1.0 / v[3];
        Some([to_srgb(v[0] * inv), to_srgb(v[1] * inv), to_srgb(v[2] * inv)])
    } else {
        None
    }
}

/// Write a linear buffer back into the image's colour channels; alpha is untouched.
fn from_lin(lin: &Lin, img: &mut RgbaImage) {
    let (w, ch) = (lin.w, lin.ch);
    img.par_chunks_mut(w * 4).zip(lin.buf.par_chunks(w * ch)).for_each(|(d, s)| {
        for (dp, sp) in d.chunks_exact_mut(4).zip(s.chunks_exact(ch)) {
            if let Some(c) = lin_px_to_srgb(sp, ch) {
                dp[..3].copy_from_slice(&c);
            }
        }
    });
}

/// Bilinear sample with clamped edges, accumulated into `acc` with weight `wt`.
#[inline]
fn sample_add(lin: &Lin, x: f32, y: f32, wt: f32, acc: &mut [f32; 4]) {
    let (w, h, ch) = (lin.w, lin.h, lin.ch);
    let x = x.clamp(0.0, (w - 1) as f32);
    let y = y.clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (x as usize, y as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let b = &lin.buf;
    let (i00, i10, i01, i11) = ((y0 * w + x0) * ch, (y0 * w + x1) * ch, (y1 * w + x0) * ch, (y1 * w + x1) * ch);
    let (w00, w10, w01, w11) = ((1.0 - fx) * (1.0 - fy), fx * (1.0 - fy), (1.0 - fx) * fy, fx * fy);
    for c in 0..ch {
        acc[c] += wt * (b[i00 + c] * w00 + b[i10 + c] * w10 + b[i01 + c] * w01 + b[i11 + c] * w11);
    }
}

// ---------------------------------------------------------------------------------------------
// Blur core: separable, interleaved f32 buffers with any channel count
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Kernel {
    /// Gaussian with this sigma (pixels).
    Gauss(f32),
    /// Box with this radius (window 2r+1).
    Box(usize),
}

enum Plan {
    /// A true, normalised kernel of odd length.
    Weights(Vec<f32>),
    /// Successive box radii.
    Boxes(Vec<usize>),
}

fn gauss_weights(sigma: f32) -> Vec<f32> {
    let half = (sigma * 3.0).ceil().max(1.0) as usize;
    let s2 = 2.0 * sigma * sigma;
    let mut k: Vec<f32> = (0..=2 * half)
        .map(|i| {
            let x = i as f32 - half as f32;
            (-x * x / s2).exp()
        })
        .collect();
    let sum: f32 = k.iter().sum();
    k.iter_mut().for_each(|v| *v /= sum);
    k
}

/// Radii of three box blurs whose combined variance best matches sigma² (Kovesi / Ivan Kutskir).
fn box_radii(sigma: f32) -> [usize; 3] {
    let n = 3.0f64;
    let s = sigma as f64;
    let w_ideal = (12.0 * s * s / n + 1.0).sqrt();
    let mut wl = w_ideal.floor() as i64;
    if wl % 2 == 0 {
        wl -= 1;
    }
    let wl = wl.max(1);
    let wu = wl + 2;
    let wlf = wl as f64;
    let m_ideal = (12.0 * s * s - n * wlf * wlf - 4.0 * n * wlf - 3.0 * n) / (-4.0 * wlf - 4.0);
    let m = m_ideal.round().clamp(0.0, 3.0) as usize;
    [0, 1, 2].map(|i| ((if i < m { wl } else { wu }) as usize - 1) / 2)
}

fn plan_for(k: Kernel) -> Plan {
    match k {
        Kernel::Gauss(s) if s <= BOX_SWITCH_SIGMA => Plan::Weights(gauss_weights(s)),
        Kernel::Gauss(s) => Plan::Boxes(box_radii(s).to_vec()),
        Kernel::Box(r) => Plan::Boxes(vec![r]),
    }
}

/// `row` with `r` copies of its first pixel before and of its last pixel after.
fn fill_padded(row: &[f32], ch: usize, r: usize, pad: &mut Vec<f32>) {
    pad.clear();
    let first = &row[..ch];
    let last = &row[row.len() - ch..];
    for _ in 0..r {
        pad.extend_from_slice(first);
    }
    pad.extend_from_slice(row);
    for _ in 0..r {
        pad.extend_from_slice(last);
    }
}

fn h_row(row: &mut [f32], ch: usize, plan: &Plan, pad: &mut Vec<f32>, out: &mut Vec<f32>) {
    let w = row.len() / ch;
    match plan {
        Plan::Weights(k) => {
            let half = k.len() / 2;
            fill_padded(row, ch, half, pad);
            out.clear();
            out.resize(row.len(), 0.0);
            for (i, &wk) in k.iter().enumerate() {
                let src = &pad[i * ch..i * ch + row.len()];
                for (o, s) in out.iter_mut().zip(src) {
                    *o += wk * *s;
                }
            }
            row.copy_from_slice(out);
        }
        Plan::Boxes(radii) => {
            // Pad once by the total radius, then let each box shrink the row, so edges clamp on
            // the original pixels (as a true Gaussian does), not between passes.
            let total: usize = radii.iter().sum();
            fill_padded(row, ch, total, pad);
            let mut len = w + 2 * total;
            for &r in radii.iter().filter(|&&r| r > 0) {
                let new_len = len - 2 * r;
                let inv = 1.0 / (2 * r + 1) as f32;
                out.clear();
                out.resize(new_len * ch, 0.0);
                let mut sum = [0f32; 4];
                for i in 0..=2 * r {
                    for c in 0..ch {
                        sum[c] += pad[i * ch + c];
                    }
                }
                for c in 0..ch {
                    out[c] = sum[c] * inv;
                }
                for x in 1..new_len {
                    let (add, sub) = ((x + 2 * r) * ch, (x - 1) * ch);
                    for c in 0..ch {
                        sum[c] += pad[add + c] - pad[sub + c];
                        out[x * ch + c] = sum[c] * inv;
                    }
                }
                std::mem::swap(pad, out);
                len = new_len;
            }
            row.copy_from_slice(&pad[..w * ch]);
        }
    }
}

fn v_weights(src: &[f32], dst: &mut [f32], rl: usize, h: usize, k: &[f32]) {
    let half = k.len() as isize / 2;
    dst.par_chunks_mut(rl).enumerate().for_each(|(y, out)| {
        out.fill(0.0);
        for (i, &wk) in k.iter().enumerate() {
            let sy = (y as isize + i as isize - half).clamp(0, h as isize - 1) as usize;
            for (o, s) in out.iter_mut().zip(&src[sy * rl..(sy + 1) * rl]) {
                *o += wk * *s;
            }
        }
    });
}

/// Vertical box blur. `src` row i holds virtual row `src_y0 + i`; `dst` row i receives virtual row
/// `dst_y0 + i`. Reads outside `src` clamp to its first or last row. Rows are split into bands;
/// each band keeps one running-sum row, so every step is a contiguous row add/subtract.
fn v_box(src: &[f32], src_y0: isize, dst: &mut [f32], dst_y0: isize, rl: usize, r: usize) {
    let src_rows = (src.len() / rl) as isize;
    let dst_rows = dst.len() / rl;
    let bands = rayon::current_num_threads().max(1) * 2;
    let band_h = dst_rows.div_ceil(bands).max(64);
    let inv = 1.0 / (2 * r + 1) as f32;
    let row = |vy: isize| {
        let i = (vy - src_y0).clamp(0, src_rows - 1) as usize;
        &src[i * rl..(i + 1) * rl]
    };
    let ri = r as isize;
    dst.par_chunks_mut(band_h * rl).enumerate().for_each(|(bi, band)| {
        let y0 = dst_y0 + (bi * band_h) as isize;
        let mut sum = vec![0f32; rl];
        for k in -ri..=ri {
            for (s, v) in sum.iter_mut().zip(row(y0 + k)) {
                *s += *v;
            }
        }
        for (i, out) in band.chunks_exact_mut(rl).enumerate() {
            let y = y0 + i as isize;
            if i > 0 {
                let (add, sub) = (row(y + ri), row(y - ri - 1));
                for ((s, a), b) in sum.iter_mut().zip(add).zip(sub) {
                    *s += *a - *b;
                }
            }
            for (o, s) in out.iter_mut().zip(&sum) {
                *o = *s * inv;
            }
        }
    });
}

fn blur_with_plan(buf: &mut Vec<f32>, w: usize, h: usize, ch: usize, plan: &Plan) {
    if w == 0 || h == 0 || buf.len() != w * h * ch {
        return;
    }
    let rl = w * ch;
    buf.par_chunks_mut(rl)
        .for_each_init(|| (Vec::new(), Vec::new()), |(pad, out), row| h_row(row, ch, plan, pad, out));
    if h == 1 {
        return; // vertical pass is the identity with clamped edges
    }
    match plan {
        Plan::Weights(k) => {
            let mut tmp = vec![0f32; buf.len()];
            v_weights(buf, &mut tmp, rl, h, k);
            std::mem::swap(buf, &mut tmp);
        }
        Plan::Boxes(radii) => {
            // Each pass produces the extra rows later passes read, so clamping happens only on
            // the original rows. Two buffers ping-pong; their row counts change per pass.
            let radii: Vec<usize> = radii.iter().copied().filter(|&r| r > 0).collect();
            let mut tmp = Vec::new();
            let mut src_y0 = 0isize;
            for i in 0..radii.len() {
                let margin: usize = radii[i + 1..].iter().sum();
                let dst_y0 = -(margin as isize);
                tmp.clear();
                tmp.resize((h + 2 * margin) * rl, 0.0);
                v_box(buf, src_y0, &mut tmp, dst_y0, rl, radii[i]);
                std::mem::swap(buf, &mut tmp);
                src_y0 = dst_y0;
            }
        }
    }
}

fn blur_buffer(buf: &mut Vec<f32>, w: usize, h: usize, ch: usize, k: Kernel) {
    blur_with_plan(buf, w, h, ch, &plan_for(k));
}

/// Gaussian blur of a single-channel float plane (any value range), edges clamped.
/// `sigma` is in pixels; values ≤ 0 leave the plane unchanged.
pub(crate) fn blur_plane(buf: &mut Vec<f32>, w: usize, h: usize, sigma: f32) {
    let sigma = sane(sigma, 0.0, 0.0, 1000.0);
    if sigma > 0.0 {
        blur_buffer(buf, w, h, 1, Kernel::Gauss(sigma));
    }
}

fn blur_rgba(img: &mut RgbaImage, k: Kernel) {
    if is_empty(img) {
        return;
    }
    let mut lin = to_lin(img);
    blur_buffer(&mut lin.buf, lin.w, lin.h, lin.ch, k);
    from_lin(&lin, img);
}

/// Gaussian blur in linear light. `radius` is the Gaussian's standard deviation in pixels
/// (clamped to 0..=1000; 0 or less does nothing). Above sigma 20 it uses three box blurs, so
/// cost does not grow with the radius. Alpha is unchanged; colour is alpha-weighted.
pub fn blur_gaussian(img: &mut RgbaImage, radius: f32) {
    let sigma = sane(radius, 0.0, 0.0, 1000.0);
    if sigma > 0.0 {
        blur_rgba(img, Kernel::Gauss(sigma));
    }
}

/// Gaussian blur of a grey image such as a mask or selection, on its raw values (no sRGB
/// decoding). Same radius meaning as [`blur_gaussian`].
pub fn blur_gray(img: &mut GrayImage, radius: f32) {
    let sigma = sane(radius, 0.0, 0.0, 1000.0);
    let (w, h) = (img.width() as usize, img.height() as usize);
    if sigma <= 0.0 || w == 0 || h == 0 {
        return;
    }
    let mut buf: Vec<f32> = img.as_raw().par_iter().map(|&v| v as f32).collect();
    blur_buffer(&mut buf, w, h, 1, Kernel::Gauss(sigma));
    img.par_iter_mut().zip(buf.par_iter()).for_each(|(d, &s)| *d = clamp_u8(s));
}

/// Luma plane (0..1, from sRGB bytes) of an image.
fn luma_plane(img: &RgbaImage) -> Vec<f32> {
    img.as_raw().par_chunks(4).map(|p| luma(p[0], p[1], p[2]) / 255.0).collect()
}

/// Clamped byte read for 3×3 neighbourhoods.
#[inline]
fn px(raw: &[u8], w: usize, h: usize, x: isize, y: isize) -> &[u8] {
    let x = x.clamp(0, w as isize - 1) as usize;
    let y = y.clamp(0, h as isize - 1) as usize;
    let i = (y * w + x) * 4;
    &raw[i..i + 4]
}

// ---------------------------------------------------------------------------------------------
// Settings structs
// ---------------------------------------------------------------------------------------------

/// Gaussian blur. `radius` 0.1..250 (standard deviation in pixels).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GaussianBlur {
    pub radius: f32,
}
impl Default for GaussianBlur {
    fn default() -> Self {
        Self { radius: 2.0 }
    }
}
impl GaussianBlur {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let r = sane(self.radius, 2.0, 0.1, 250.0);
        masked(img, mask, |img| blur_gaussian(img, r));
    }
}

/// Box (mean) blur in linear light. `radius` 0..250 pixels, rounded; window is 2r+1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoxBlur {
    pub radius: f32,
}
impl Default for BoxBlur {
    fn default() -> Self {
        Self { radius: 0.0 }
    }
}
impl BoxBlur {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let r = sane(self.radius, 0.0, 0.0, 250.0).round() as usize;
        if r == 0 {
            return;
        }
        masked(img, mask, |img| blur_rgba(img, Kernel::Box(r)));
    }
}

/// Linear motion blur. `angle_deg` any (0 = horizontal, counter-clockwise), `distance` 0..500
/// pixels (total streak length).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MotionBlur {
    pub angle_deg: f32,
    pub distance: f32,
}
impl Default for MotionBlur {
    fn default() -> Self {
        Self { angle_deg: 0.0, distance: 0.0 }
    }
}
impl MotionBlur {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let dist = sane(self.distance, 0.0, 0.0, 500.0);
        let ang = sane(self.angle_deg, 0.0, -36000.0, 36000.0).to_radians();
        if dist < 0.5 {
            return;
        }
        let (dx, dy) = (ang.cos(), -ang.sin());
        let n = (dist.ceil() as usize + 1).clamp(2, 257);
        masked(img, mask, |img| {
            let lin = to_lin(img);
            let mut out = vec![0f32; lin.buf.len()];
            let inv = 1.0 / n as f32;
            out.par_chunks_mut(lin.w * lin.ch).enumerate().for_each(|(y, row)| {
                for (x, o) in row.chunks_exact_mut(lin.ch).enumerate() {
                    let mut acc = [0f32; 4];
                    for i in 0..n {
                        let t = (i as f32 / (n - 1) as f32 - 0.5) * dist;
                        sample_add(&lin, x as f32 + t * dx, y as f32 + t * dy, inv, &mut acc);
                    }
                    o.copy_from_slice(&acc[..lin.ch]);
                }
            });
            from_lin(&Lin { buf: out, ..lin }, img);
        });
    }
}

/// Radial zoom blur toward `center` (fractions 0..1 of width and height). `amount` 0..100.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RadialZoomBlur {
    pub amount: f32,
    pub center: (f32, f32),
}
impl Default for RadialZoomBlur {
    fn default() -> Self {
        Self { amount: 0.0, center: (0.5, 0.5) }
    }
}
impl RadialZoomBlur {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let strength = sane(self.amount, 0.0, 0.0, 100.0) / 100.0 * 0.5;
        let cx = sane(self.center.0, 0.5, 0.0, 1.0);
        let cy = sane(self.center.1, 0.5, 0.0, 1.0);
        masked(img, mask, |img| {
            let lin = to_lin(img);
            let (cx, cy) = (cx * lin.w as f32 - 0.5, cy * lin.h as f32 - 0.5);
            let mut out = vec![0f32; lin.buf.len()];
            out.par_chunks_mut(lin.w * lin.ch).enumerate().for_each(|(y, row)| {
                for (x, o) in row.chunks_exact_mut(lin.ch).enumerate() {
                    let (vx, vy) = (x as f32 - cx, y as f32 - cy);
                    let len = (vx * vx + vy * vy).sqrt() * strength;
                    let n = (len.ceil() as usize + 1).clamp(1, 65);
                    let mut acc = [0f32; 4];
                    let inv = 1.0 / n as f32;
                    for i in 0..n {
                        let s = if n > 1 { i as f32 / (n - 1) as f32 * strength } else { 0.0 };
                        sample_add(&lin, x as f32 - vx * s, y as f32 - vy * s, inv, &mut acc);
                    }
                    o.copy_from_slice(&acc[..lin.ch]);
                }
            });
            from_lin(&Lin { buf: out, ..lin }, img);
        });
    }
}

/// Unsharp mask. `amount` 0..500 %, `radius` 0.1..250 px, `threshold` 0..255 (sRGB levels a
/// channel must differ from its blur before it is sharpened).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnsharpMask {
    pub amount: f32,
    pub radius: f32,
    pub threshold: f32,
}
impl Default for UnsharpMask {
    fn default() -> Self {
        Self { amount: 0.0, radius: 1.0, threshold: 0.0 }
    }
}
impl UnsharpMask {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let amt = sane(self.amount, 0.0, 0.0, 500.0) / 100.0;
        let radius = sane(self.radius, 1.0, 0.1, 250.0);
        let th = sane(self.threshold, 0.0, 0.0, 255.0);
        masked(img, mask, |img| {
            let mut blurred = img.clone();
            blur_gaussian(&mut blurred, radius);
            let rl = img.width() as usize * 4;
            img.par_chunks_mut(rl).zip(blurred.par_chunks(rl)).for_each(|(d, b)| {
                for (dp, bp) in d.chunks_exact_mut(4).zip(b.chunks_exact(4)) {
                    for c in 0..3 {
                        let diff = dp[c] as f32 - bp[c] as f32;
                        if diff.abs() >= th {
                            dp[c] = clamp_u8(dp[c] as f32 + amt * diff);
                        }
                    }
                }
            });
        });
    }
}

/// 3×3 Laplacian sharpen. `amount` 0..500 %; 100 is the classic [0 -1 0; -1 5 -1; 0 -1 0].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sharpen {
    pub amount: f32,
}
impl Default for Sharpen {
    fn default() -> Self {
        Self { amount: 0.0 }
    }
}
impl Sharpen {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let amt = sane(self.amount, 0.0, 0.0, 500.0) / 100.0;
        masked(img, mask, |img| {
            let src = img.clone();
            let (w, h) = (img.width() as usize, img.height() as usize);
            let raw = src.as_raw();
            img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                let y = y as isize;
                for (x, d) in row.chunks_exact_mut(4).enumerate() {
                    let x = x as isize;
                    let (p, n, s) = (px(raw, w, h, x, y), px(raw, w, h, x, y - 1), px(raw, w, h, x, y + 1));
                    let (e, wv) = (px(raw, w, h, x + 1, y), px(raw, w, h, x - 1, y));
                    for c in 0..3 {
                        let lap = 4.0 * p[c] as f32 - n[c] as f32 - s[c] as f32 - e[c] as f32 - wv[c] as f32;
                        d[c] = clamp_u8(p[c] as f32 + amt * lap);
                    }
                }
            });
        });
    }
}

/// Median filter for noise reduction. `radius` 1..10 (window 2r+1 square), per RGB channel.
/// Uses a sliding histogram with a tracked median, so cost is O(r) per pixel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Median {
    pub radius: u32,
}
impl Default for Median {
    fn default() -> Self {
        Self { radius: 1 }
    }
}
impl Median {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let r = self.radius.clamp(1, 10) as isize;
        masked(img, mask, |img| {
            let src = img.clone();
            let (w, h) = (img.width() as usize, img.height() as usize);
            let raw = src.as_raw();
            let side = (2 * r + 1) as u32;
            let half = side * side / 2; // 0-based rank of the median
            img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                let y = y as isize;
                let mut hist = [[0u32; 256]; 3];
                for dy in -r..=r {
                    for dx in -r..=r {
                        let p = px(raw, w, h, dx, y + dy);
                        for c in 0..3 {
                            hist[c][p[c] as usize] += 1;
                        }
                    }
                }
                let mut med = [0usize; 3];
                let mut lt = [0u32; 3]; // count of window values below med
                for c in 0..3 {
                    while lt[c] + hist[c][med[c]] <= half {
                        lt[c] += hist[c][med[c]];
                        med[c] += 1;
                    }
                }
                for (x, d) in row.chunks_exact_mut(4).enumerate() {
                    let x = x as isize;
                    if x > 0 {
                        for dy in -r..=r {
                            let rem = px(raw, w, h, x - r - 1, y + dy);
                            let add = px(raw, w, h, x + r, y + dy);
                            for c in 0..3 {
                                let (rv, av) = (rem[c] as usize, add[c] as usize);
                                hist[c][rv] -= 1;
                                if rv < med[c] {
                                    lt[c] -= 1;
                                }
                                hist[c][av] += 1;
                                if av < med[c] {
                                    lt[c] += 1;
                                }
                            }
                        }
                        for c in 0..3 {
                            while lt[c] > half {
                                med[c] -= 1;
                                lt[c] -= hist[c][med[c]];
                            }
                            while lt[c] + hist[c][med[c]] <= half {
                                lt[c] += hist[c][med[c]];
                                med[c] += 1;
                            }
                        }
                    }
                    for c in 0..3 {
                        d[c] = med[c] as u8;
                    }
                }
            });
        });
    }
}

#[inline]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn unit(state: &mut u64) -> f32 {
    (splitmix64(state) >> 40) as f32 / (1u64 << 24) as f32
}

/// Add noise. `amount` 0..100 (100 ≈ ±127 levels, triangular distribution), `monochrome`
/// adds the same value to R, G and B. Deterministic for a seed: each row has its own stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct AddNoise {
    pub amount: f32,
    pub monochrome: bool,
    pub seed: u64,
}
impl AddNoise {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let amp = sane(self.amount, 0.0, 0.0, 100.0) * 1.275;
        let (seed, mono) = (self.seed, self.monochrome);
        masked(img, mask, |img| {
            let rl = img.width() as usize * 4;
            img.par_chunks_mut(rl).enumerate().for_each(|(y, row)| {
                let mut s = y as u64;
                let mut state = seed ^ splitmix64(&mut s);
                for p in row.chunks_exact_mut(4) {
                    if mono {
                        let n = (unit(&mut state) + unit(&mut state) - 1.0) * amp;
                        for c in 0..3 {
                            p[c] = clamp_u8(p[c] as f32 + n);
                        }
                    } else {
                        for c in 0..3 {
                            let n = (unit(&mut state) + unit(&mut state) - 1.0) * amp;
                            p[c] = clamp_u8(p[c] as f32 + n);
                        }
                    }
                }
            });
        });
    }
}

/// Sobel edge magnitude per RGB channel (edges bright on black).
fn edge_detect(img: &mut RgbaImage, mask: Option<&GrayImage>) {
    masked(img, mask, |img| {
        let src = img.clone();
        let (w, h) = (img.width() as usize, img.height() as usize);
        let raw = src.as_raw();
        img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
            let y = y as isize;
            for (x, d) in row.chunks_exact_mut(4).enumerate() {
                let x = x as isize;
                let g = |dx: isize, dy: isize, c: usize| px(raw, w, h, x + dx, y + dy)[c] as f32;
                for c in 0..3 {
                    let gx = g(1, -1, c) + 2.0 * g(1, 0, c) + g(1, 1, c) - g(-1, -1, c) - 2.0 * g(-1, 0, c) - g(-1, 1, c);
                    let gy = g(-1, 1, c) + 2.0 * g(0, 1, c) + g(1, 1, c) - g(-1, -1, c) - 2.0 * g(0, -1, c) - g(1, -1, c);
                    d[c] = clamp_u8((gx * gx + gy * gy).sqrt() * 0.5);
                }
            }
        });
    });
}

/// Emboss: grey relief lit from `angle_deg` (0 = from the right, counter-clockwise).
/// `height` 1..10 px, `amount` 1..500 %.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Emboss {
    pub angle_deg: f32,
    pub height: f32,
    pub amount: f32,
}
impl Default for Emboss {
    fn default() -> Self {
        Self { angle_deg: 135.0, height: 3.0, amount: 100.0 }
    }
}
impl Emboss {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let ang = sane(self.angle_deg, 135.0, -36000.0, 36000.0).to_radians();
        let height = sane(self.height, 3.0, 1.0, 10.0);
        let amt = sane(self.amount, 100.0, 1.0, 500.0) / 100.0;
        let (dx, dy) = (ang.cos() * height, -ang.sin() * height);
        masked(img, mask, |img| {
            let (w, h) = (img.width() as usize, img.height() as usize);
            let lum = Lin { buf: luma_plane(img), w, h, ch: 1 };
            img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                for (x, d) in row.chunks_exact_mut(4).enumerate() {
                    let mut a = [0f32; 4];
                    sample_add(&lum, x as f32 + dx, y as f32 + dy, 1.0, &mut a);
                    sample_add(&lum, x as f32 - dx, y as f32 - dy, -1.0, &mut a);
                    let v = clamp_u8(128.0 + amt * a[0] * 255.0);
                    d[..3].fill(v);
                }
            });
        });
    }
}

/// Pixelate into `size`×`size` blocks (2..200) of their linear-light average colour.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pixelate {
    pub size: u32,
}
impl Default for Pixelate {
    fn default() -> Self {
        Self { size: 8 }
    }
}
impl Pixelate {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let s = self.size.clamp(2, 200) as usize;
        masked(img, mask, |img| {
            let lin = to_lin(img);
            let (w, ch) = (lin.w, lin.ch);
            img.par_chunks_mut(w * 4 * s).enumerate().for_each(|(by, band)| {
                let y0 = by * s;
                let bh = band.len() / (w * 4);
                for bx in (0..w).step_by(s) {
                    let bw = s.min(w - bx);
                    let mut acc = [0f32; 4];
                    for yy in 0..bh {
                        let base = ((y0 + yy) * w + bx) * ch;
                        for v in lin.buf[base..base + bw * ch].chunks_exact(ch) {
                            for c in 0..ch {
                                acc[c] += v[c];
                            }
                        }
                    }
                    let inv = 1.0 / (bw * bh) as f32;
                    acc.iter_mut().for_each(|v| *v *= inv);
                    if let Some(col) = lin_px_to_srgb(&acc[..ch], ch) {
                        for yy in 0..bh {
                            let row = &mut band[yy * w * 4..(yy + 1) * w * 4];
                            for p in row[bx * 4..(bx + bw) * 4].chunks_exact_mut(4) {
                                p[..3].copy_from_slice(&col);
                            }
                        }
                    }
                }
            });
        });
    }
}

#[inline]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Vignette. `amount` -100..100 (negative darkens, positive lightens the edges), `size` 0..100
/// (how far out the effect starts), `roundness` -100..100 (negative more rectangular, 0 follows
/// the frame, 100 a circle), `feather` 0..100 (softness of the transition).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Vignette {
    pub amount: f32,
    pub size: f32,
    pub roundness: f32,
    pub feather: f32,
}
impl Default for Vignette {
    fn default() -> Self {
        Self { amount: 0.0, size: 50.0, roundness: 0.0, feather: 50.0 }
    }
}
impl Vignette {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let amt = sane(self.amount, 0.0, -100.0, 100.0) / 100.0;
        let size = sane(self.size, 50.0, 0.0, 100.0) / 100.0;
        let round = sane(self.roundness, 0.0, -100.0, 100.0) / 100.0;
        let feather = sane(self.feather, 50.0, 0.0, 100.0) / 100.0;
        let (w, h) = (img.width() as usize, img.height() as usize);
        if w == 0 || h == 0 {
            return;
        }
        let m = w.max(h) as f32;
        let (sx, sy) = if round > 0.0 {
            (1.0 + (w as f32 / m - 1.0) * round, 1.0 + (h as f32 / m - 1.0) * round)
        } else {
            (1.0, 1.0)
        };
        let p = if round < 0.0 { 2.0 - round * 8.0 } else { 2.0 };
        let inner = size * 1.2;
        let outer = inner + 0.05 + feather;
        masked(img, mask, |img| {
            img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                let v = (((y as f32 + 0.5) / h as f32) * 2.0 - 1.0) * sy;
                for (x, px) in row.chunks_exact_mut(4).enumerate() {
                    let u = (((x as f32 + 0.5) / w as f32) * 2.0 - 1.0) * sx;
                    let d = (u.abs().powf(p) + v.abs().powf(p)).powf(1.0 / p);
                    let t = smoothstep(inner, outer, d) * amt;
                    for c in 0..3 {
                        let l = to_linear(px[c]);
                        let l = if t < 0.0 { l * (1.0 + t) } else { l + (1.0 - l) * t };
                        px[c] = to_srgb(l);
                    }
                }
            });
        });
    }
}

/// Clarity: midtone local contrast from a large-radius unsharp on luminance. `amount` -100..100.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Clarity {
    pub amount: f32,
}
impl Clarity {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let amt = sane(self.amount, 0.0, -100.0, 100.0) / 100.0;
        masked(img, mask, |img| {
            let (w, h) = (img.width() as usize, img.height() as usize);
            let lum = luma_plane(img);
            let mut base = lum.clone();
            blur_plane(&mut base, w, h, (w.min(h) as f32 * 0.02).clamp(2.0, 80.0));
            img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                for (x, p) in row.chunks_exact_mut(4).enumerate() {
                    let i = y * w + x;
                    let l = lum[i];
                    let mid = (1.0 - (2.0 * l - 1.0).powi(2)).max(0.0);
                    let delta = amt * 1.5 * (l - base[i]) * mid * 255.0;
                    for c in 0..3 {
                        p[c] = clamp_u8(p[c] as f32 + delta);
                    }
                }
            });
        });
    }
}

/// Dehaze using a simplified dark-channel prior (a blurred min-channel instead of a min filter).
/// `amount` -100..100; negative adds haze.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Dehaze {
    pub amount: f32,
}
impl Dehaze {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let amt = sane(self.amount, 0.0, -100.0, 100.0) / 100.0;
        masked(img, mask, |img| {
            let (w, h) = (img.width() as usize, img.height() as usize);
            let raw = img.as_raw();
            let dark_bytes: Vec<u8> = raw.par_chunks(4).map(|p| p[0].min(p[1]).min(p[2])).collect();
            // Atmospheric light: mean colour of the haziest 0.1% of pixels (by dark channel).
            let mut hist = [0u64; 256];
            dark_bytes.iter().for_each(|&d| hist[d as usize] += 1);
            let want = ((w * h) as f64 * 0.001).ceil().max(1.0) as u64;
            let (mut thr, mut cum) = (255usize, 0u64);
            loop {
                cum += hist[thr];
                if cum >= want || thr == 0 {
                    break;
                }
                thr -= 1;
            }
            let (sum, n) = raw
                .par_chunks(4)
                .zip(dark_bytes.par_iter())
                .filter(|(_, d)| **d as usize >= thr)
                .map(|(p, _)| ([p[0] as f64, p[1] as f64, p[2] as f64], 1u64))
                .reduce(|| ([0.0; 3], 0), |a, b| ([a.0[0] + b.0[0], a.0[1] + b.0[1], a.0[2] + b.0[2]], a.1 + b.1));
            let air = sum.map(|s| ((s / n.max(1) as f64 / 255.0) as f32).max(0.05));
            let air_min = air[0].min(air[1]).min(air[2]);
            let mut dark: Vec<f32> = dark_bytes.par_iter().map(|&d| d as f32 / 255.0).collect();
            blur_plane(&mut dark, w, h, (w.min(h) as f32 * 0.01).clamp(1.0, 30.0));
            img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                for (x, p) in row.chunks_exact_mut(4).enumerate() {
                    for c in 0..3 {
                        let i = p[c] as f32 / 255.0;
                        let o = if amt >= 0.0 {
                            let t = (1.0 - 0.95 * amt * dark[y * w + x] / air_min).max(0.1);
                            (i - air[c]) / t + air[c]
                        } else {
                            i + (air[c] - i) * (-amt) * 0.6
                        };
                        p[c] = clamp_u8(o * 255.0);
                    }
                }
            });
        });
    }
}

/// Glow: screen a linear-light Gaussian blur over the image. `radius` 1..250 px,
/// `strength` 0..100.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Glow {
    pub radius: f32,
    pub strength: f32,
}
impl Default for Glow {
    fn default() -> Self {
        Self { radius: 20.0, strength: 0.0 }
    }
}
impl Glow {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let radius = sane(self.radius, 20.0, 1.0, 250.0);
        let s = sane(self.strength, 0.0, 0.0, 100.0) / 100.0;
        masked(img, mask, |img| {
            let mut blurred = img.clone();
            blur_gaussian(&mut blurred, radius);
            let rl = img.width() as usize * 4;
            img.par_chunks_mut(rl).zip(blurred.par_chunks(rl)).for_each(|(d, b)| {
                for (dp, bp) in d.chunks_exact_mut(4).zip(b.chunks_exact(4)) {
                    for c in 0..3 {
                        let (l, g) = (to_linear(dp[c]), to_linear(bp[c]) * s);
                        dp[c] = to_srgb(1.0 - (1.0 - l) * (1.0 - g));
                    }
                }
            });
        });
    }
}

// ---------------------------------------------------------------------------------------------
// The Filter enum
// ---------------------------------------------------------------------------------------------

/// A spatial filter with its settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Filter {
    GaussianBlur(GaussianBlur),
    BoxBlur(BoxBlur),
    MotionBlur(MotionBlur),
    RadialZoomBlur(RadialZoomBlur),
    UnsharpMask(UnsharpMask),
    Sharpen(Sharpen),
    Median(Median),
    AddNoise(AddNoise),
    EdgeDetect,
    Emboss(Emboss),
    Pixelate(Pixelate),
    Vignette(Vignette),
    Clarity(Clarity),
    Dehaze(Dehaze),
    Glow(Glow),
}

impl Filter {
    /// Every variant with default settings, in menu order.
    pub fn all_defaults() -> Vec<Filter> {
        vec![
            Filter::GaussianBlur(Default::default()),
            Filter::BoxBlur(Default::default()),
            Filter::MotionBlur(Default::default()),
            Filter::RadialZoomBlur(Default::default()),
            Filter::UnsharpMask(Default::default()),
            Filter::Sharpen(Default::default()),
            Filter::Median(Default::default()),
            Filter::AddNoise(Default::default()),
            Filter::EdgeDetect,
            Filter::Emboss(Default::default()),
            Filter::Pixelate(Default::default()),
            Filter::Vignette(Default::default()),
            Filter::Clarity(Default::default()),
            Filter::Dehaze(Default::default()),
            Filter::Glow(Default::default()),
        ]
    }

    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        match self {
            Filter::GaussianBlur(f) => f.apply(img, mask),
            Filter::BoxBlur(f) => f.apply(img, mask),
            Filter::MotionBlur(f) => f.apply(img, mask),
            Filter::RadialZoomBlur(f) => f.apply(img, mask),
            Filter::UnsharpMask(f) => f.apply(img, mask),
            Filter::Sharpen(f) => f.apply(img, mask),
            Filter::Median(f) => f.apply(img, mask),
            Filter::AddNoise(f) => f.apply(img, mask),
            Filter::EdgeDetect => edge_detect(img, mask),
            Filter::Emboss(f) => f.apply(img, mask),
            Filter::Pixelate(f) => f.apply(img, mask),
            Filter::Vignette(f) => f.apply(img, mask),
            Filter::Clarity(f) => f.apply(img, mask),
            Filter::Dehaze(f) => f.apply(img, mask),
            Filter::Glow(f) => f.apply(img, mask),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Filter::GaussianBlur(_) => "Gaussian Blur",
            Filter::BoxBlur(_) => "Box Blur",
            Filter::MotionBlur(_) => "Motion Blur",
            Filter::RadialZoomBlur(_) => "Radial Zoom Blur",
            Filter::UnsharpMask(_) => "Unsharp Mask",
            Filter::Sharpen(_) => "Sharpen",
            Filter::Median(_) => "Median",
            Filter::AddNoise(_) => "Add Noise",
            Filter::EdgeDetect => "Edge Detect",
            Filter::Emboss(_) => "Emboss",
            Filter::Pixelate(_) => "Pixelate",
            Filter::Vignette(_) => "Vignette",
            Filter::Clarity(_) => "Clarity",
            Filter::Dehaze(_) => "Dehaze",
            Filter::Glow(_) => "Glow",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Luma, Rgba};

    fn rand_img(w: u32, h: u32, seed: u64) -> RgbaImage {
        let mut s = seed;
        RgbaImage::from_fn(w, h, |_, _| {
            let v = splitmix64(&mut s);
            Rgba([v as u8, (v >> 8) as u8, (v >> 16) as u8, 255])
        })
    }

    fn max_diff(a: &RgbaImage, b: &RgbaImage) -> u8 {
        a.as_raw().iter().zip(b.as_raw()).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
    }

    fn linear_mean(img: &RgbaImage) -> f64 {
        let raw = img.as_raw();
        let s: f64 = raw.chunks_exact(4).flat_map(|p| p[..3].iter()).map(|&v| to_linear(v) as f64).sum();
        s / (raw.len() / 4 * 3) as f64
    }

    /// Variants whose defaults are documented as no-ops.
    fn neutral_defaults() -> Vec<Filter> {
        vec![
            Filter::BoxBlur(Default::default()),
            Filter::MotionBlur(Default::default()),
            Filter::RadialZoomBlur(Default::default()),
            Filter::UnsharpMask(Default::default()),
            Filter::Sharpen(Default::default()),
            Filter::AddNoise(Default::default()),
            Filter::Vignette(Default::default()),
            Filter::Clarity(Default::default()),
            Filter::Dehaze(Default::default()),
            Filter::Glow(Default::default()),
        ]
    }

    fn extremes() -> Vec<Filter> {
        let mut v = Vec::new();
        for &x in &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1e9, 0.0, 1e9] {
            v.push(Filter::GaussianBlur(GaussianBlur { radius: x }));
            v.push(Filter::BoxBlur(BoxBlur { radius: x }));
            v.push(Filter::MotionBlur(MotionBlur { angle_deg: x, distance: x }));
            v.push(Filter::RadialZoomBlur(RadialZoomBlur { amount: x, center: (x, -x) }));
            v.push(Filter::UnsharpMask(UnsharpMask { amount: x, radius: x, threshold: x }));
            v.push(Filter::Sharpen(Sharpen { amount: x }));
            v.push(Filter::AddNoise(AddNoise { amount: x, monochrome: true, seed: u64::MAX }));
            v.push(Filter::Emboss(Emboss { angle_deg: x, height: x, amount: x }));
            v.push(Filter::Vignette(Vignette { amount: x, size: x, roundness: x, feather: x }));
            v.push(Filter::Vignette(Vignette { amount: x, size: -x, roundness: -x, feather: 0.0 }));
            v.push(Filter::Clarity(Clarity { amount: x }));
            v.push(Filter::Dehaze(Dehaze { amount: x }));
            v.push(Filter::Glow(Glow { radius: x, strength: x }));
        }
        for &n in &[0u32, 1, 10, 11, u32::MAX] {
            v.push(Filter::Median(Median { radius: n }));
            v.push(Filter::Pixelate(Pixelate { size: n }));
        }
        v
    }

    #[test]
    fn neutral_defaults_are_identity() {
        let img = rand_img(23, 17, 1);
        for f in neutral_defaults() {
            let mut out = img.clone();
            f.apply(&mut out, None);
            assert!(max_diff(&img, &out) <= 1, "{} changed the image", f.name());
        }
    }

    #[test]
    fn no_panic_on_tiny_shapes_and_extreme_params() {
        let mut all = Filter::all_defaults();
        all.extend(extremes());
        for (w, h) in [(0, 0), (0, 3), (3, 0), (1, 1), (1, 5), (5, 1), (2, 3)] {
            for f in &all {
                let mut img = rand_img(w, h, 7);
                f.apply(&mut img, None);
                let mask = GrayImage::from_pixel(w, h, Luma([128]));
                f.apply(&mut img, Some(&mask));
            }
        }
        let mut g = GrayImage::new(0, 0);
        blur_gray(&mut g, 5.0);
        let mut g = GrayImage::from_pixel(1, 1, Luma([9]));
        blur_gray(&mut g, 250.0);
        assert_eq!(g.get_pixel(0, 0).0[0], 9);
    }

    #[test]
    fn spatial_filters_leave_solid_colour_unchanged() {
        let img = RgbaImage::from_pixel(19, 11, Rgba([200, 90, 30, 255]));
        let filters = [
            Filter::GaussianBlur(GaussianBlur { radius: 1.3 }),
            Filter::GaussianBlur(GaussianBlur { radius: 60.0 }),
            Filter::BoxBlur(BoxBlur { radius: 4.0 }),
            Filter::MotionBlur(MotionBlur { angle_deg: 33.0, distance: 25.0 }),
            Filter::RadialZoomBlur(RadialZoomBlur { amount: 80.0, center: (0.2, 0.7) }),
            Filter::Median(Median { radius: 3 }),
            Filter::Pixelate(Pixelate { size: 5 }),
            Filter::UnsharpMask(UnsharpMask { amount: 300.0, radius: 3.0, threshold: 0.0 }),
            Filter::Sharpen(Sharpen { amount: 200.0 }),
            Filter::Clarity(Clarity { amount: 100.0 }),
        ];
        for f in filters {
            let mut out = img.clone();
            f.apply(&mut out, None);
            assert!(max_diff(&img, &out) <= 1, "{} changed a solid colour", f.name());
        }
    }

    #[test]
    fn blur_preserves_linear_mean() {
        // Checkerboard of black and white: linear mean is 0.5 (sRGB mean of output is ~188).
        let img = RgbaImage::from_fn(40, 30, |x, y| if (x + y) % 2 == 0 { Rgba([255; 4]) } else { Rgba([0, 0, 0, 255]) });
        for r in [1.5, 8.0, 30.0] {
            let mut out = img.clone();
            blur_gaussian(&mut out, r);
            assert!((linear_mean(&out) - linear_mean(&img)).abs() < 0.01, "radius {r}");
            // And it really did blur: the checker is gone.
            let p = out.get_pixel(20, 15).0[0];
            assert!((180..=196).contains(&p), "radius {r}: centre pixel {p}");
        }
    }

    /// Variance of a blurred impulse must equal sigma² for both the kernel and the 3-box path.
    #[test]
    fn impulse_variance_matches_sigma() {
        for sigma in [3.0f32, 12.0, 25.0, 60.0] {
            let n = 801;
            let mut buf = vec![0f32; n];
            buf[n / 2] = 1.0;
            blur_buffer(&mut buf, n, 1, 1, Kernel::Gauss(sigma));
            let sum: f32 = buf.iter().sum();
            let var: f32 = buf.iter().enumerate().map(|(i, v)| v * (i as f32 - (n / 2) as f32).powi(2)).sum::<f32>() / sum;
            assert!((sum - 1.0).abs() < 1e-3, "sigma {sigma}: sum {sum}");
            assert!((var.sqrt() - sigma).abs() / sigma < 0.05, "sigma {sigma}: got std {}", var.sqrt());
        }
    }

    #[test]
    fn box_path_matches_true_gaussian() {
        let img = rand_img(120, 90, 3);
        let lin = to_lin(&img);
        for sigma in [20.5f32, 30.0] {
            let mut a = lin.buf.clone();
            let mut b = lin.buf.clone();
            blur_with_plan(&mut a, lin.w, lin.h, lin.ch, &Plan::Weights(gauss_weights(sigma)));
            blur_with_plan(&mut b, lin.w, lin.h, lin.ch, &Plan::Boxes(box_radii(sigma).to_vec()));
            let md = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max);
            assert!(md < 0.01, "sigma {sigma}: max diff {md}");
        }
        // Either side of the switch looks the same.
        let (mut a, mut b) = (img.clone(), img.clone());
        blur_gaussian(&mut a, BOX_SWITCH_SIGMA - 0.01);
        blur_gaussian(&mut b, BOX_SWITCH_SIGMA + 0.01);
        assert!(max_diff(&a, &b) <= 3, "diff {}", max_diff(&a, &b));
    }

    #[test]
    fn blur_is_separable_in_both_axes() {
        // A single white column on black must spread horizontally but not vertically differ.
        let img = RgbaImage::from_fn(31, 7, |x, _| if x == 15 { Rgba([255; 4]) } else { Rgba([0, 0, 0, 255]) });
        let mut out = img.clone();
        blur_gaussian(&mut out, 2.0);
        for y in 0..7 {
            assert_eq!(out.get_pixel(14, y), out.get_pixel(14, 0));
            assert_eq!(out.get_pixel(14, y), out.get_pixel(16, y));
        }
        assert!(out.get_pixel(15, 3).0[0] < 255 && out.get_pixel(13, 3).0[0] > 0);
        // Transposed.
        let img = RgbaImage::from_fn(7, 31, |_, y| if y == 15 { Rgba([255; 4]) } else { Rgba([0, 0, 0, 255]) });
        let mut out = img.clone();
        blur_gaussian(&mut out, 25.0);
        for x in 0..7 {
            assert_eq!(out.get_pixel(x, 14), out.get_pixel(0, 14));
        }
        assert!(out.get_pixel(3, 15).0[0] < 255 && out.get_pixel(3, 5).0[0] > 0);
    }

    #[test]
    fn transparent_colour_does_not_bleed_and_alpha_is_kept() {
        let img = RgbaImage::from_fn(20, 6, |x, _| if x < 10 { Rgba([255, 0, 0, 0]) } else { Rgba([0, 0, 255, 255]) });
        for f in [
            Filter::GaussianBlur(GaussianBlur { radius: 3.0 }),
            Filter::GaussianBlur(GaussianBlur { radius: 40.0 }),
            Filter::BoxBlur(BoxBlur { radius: 3.0 }),
            Filter::MotionBlur(MotionBlur { angle_deg: 0.0, distance: 12.0 }),
            Filter::Pixelate(Pixelate { size: 4 }),
        ] {
            let mut out = img.clone();
            f.apply(&mut out, None);
            for (o, i) in out.pixels().zip(img.pixels()) {
                assert_eq!(o.0[3], i.0[3], "{}: alpha changed", f.name());
                if i.0[3] == 255 {
                    assert_eq!(o.0[0], 0, "{}: red bled into opaque blue", f.name());
                }
            }
        }
    }

    #[test]
    fn blur_gray_works_on_raw_values() {
        let mut g = GrayImage::from_fn(30, 3, |x, _| if x < 15 { Luma([0]) } else { Luma([255]) });
        blur_gray(&mut g, 4.0);
        // Raw-value blur: the two pixels straddling the edge average to ~127, not the linear-light ~188.
        let mid = (g.get_pixel(14, 1).0[0] as u32 + g.get_pixel(15, 1).0[0] as u32) / 2;
        assert!((125..=130).contains(&mid), "{mid}");
        assert_eq!(g.get_pixel(0, 0).0[0], 0);
        assert_eq!(g.get_pixel(29, 2).0[0], 255);
    }

    #[test]
    fn zero_mask_changes_nothing_and_half_mask_changes_half() {
        let img = rand_img(24, 10, 5);
        let zero = GrayImage::new(24, 10);
        let half = GrayImage::from_fn(24, 10, |x, _| Luma([if x < 12 { 255 } else { 0 }]));
        for f in [
            Filter::GaussianBlur(GaussianBlur { radius: 3.0 }),
            Filter::AddNoise(AddNoise { amount: 50.0, monochrome: false, seed: 1 }),
            Filter::Median(Median { radius: 2 }),
            Filter::EdgeDetect,
        ] {
            let mut out = img.clone();
            f.apply(&mut out, Some(&zero));
            assert_eq!(out, img, "{}", f.name());

            let mut full = img.clone();
            f.apply(&mut full, None);
            let mut out = img.clone();
            f.apply(&mut out, Some(&half));
            for (x, y, p) in out.enumerate_pixels() {
                let expect = if x < 12 { full.get_pixel(x, y) } else { img.get_pixel(x, y) };
                assert_eq!(p, expect, "{} at {x},{y}", f.name());
            }
        }
    }

    #[test]
    fn median_removes_salt_pixel() {
        let mut img = RgbaImage::from_pixel(9, 7, Rgba([100, 100, 100, 255]));
        img.put_pixel(4, 3, Rgba([255, 255, 255, 255]));
        Filter::Median(Median { radius: 1 }).apply(&mut img, None);
        assert!(img.pixels().all(|p| p.0 == [100, 100, 100, 255]));
    }

    #[test]
    fn median_matches_brute_force() {
        let img = rand_img(17, 13, 9);
        for r in [1u32, 2, 4] {
            let mut out = img.clone();
            Filter::Median(Median { radius: r }).apply(&mut out, None);
            let ri = r as isize;
            for (x, y, p) in out.enumerate_pixels() {
                for c in 0..3 {
                    let mut v = Vec::new();
                    for dy in -ri..=ri {
                        for dx in -ri..=ri {
                            v.push(px(img.as_raw(), 17, 13, x as isize + dx, y as isize + dy)[c]);
                        }
                    }
                    v.sort();
                    assert_eq!(p.0[c], v[v.len() / 2], "r {r} at {x},{y} c {c}");
                }
            }
        }
    }

    #[test]
    fn add_noise_is_deterministic_and_chunking_independent() {
        let img = RgbaImage::from_pixel(37, 29, Rgba([128, 128, 128, 255]));
        let f = Filter::AddNoise(AddNoise { amount: 40.0, monochrome: false, seed: 42 });
        let (mut a, mut b) = (img.clone(), img.clone());
        f.apply(&mut a, None);
        f.apply(&mut b, None);
        assert_eq!(a, b);
        assert_ne!(a, img);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        let mut c = img.clone();
        pool.install(|| f.apply(&mut c, None));
        assert_eq!(a, c);
        let mut d = img.clone();
        Filter::AddNoise(AddNoise { amount: 40.0, monochrome: false, seed: 43 }).apply(&mut d, None);
        assert_ne!(a, d);
        // Rows must not repeat each other.
        assert_ne!(a.get_pixel(5, 0), a.get_pixel(5, 1));
        let mut m = img.clone();
        Filter::AddNoise(AddNoise { amount: 40.0, monochrome: true, seed: 42 }).apply(&mut m, None);
        assert!(m.pixels().all(|p| p.0[0] == p.0[1] && p.0[1] == p.0[2]));
    }

    #[test]
    fn unsharp_increases_edge_contrast_and_respects_threshold() {
        let img = RgbaImage::from_fn(20, 4, |x, _| if x < 10 { Rgba([80, 80, 80, 255]) } else { Rgba([160, 160, 160, 255]) });
        let mut out = img.clone();
        Filter::UnsharpMask(UnsharpMask { amount: 150.0, radius: 2.0, threshold: 0.0 }).apply(&mut out, None);
        assert!(out.get_pixel(9, 1).0[0] < 80 && out.get_pixel(10, 1).0[0] > 160);
        let mut out = img.clone();
        Filter::UnsharpMask(UnsharpMask { amount: 150.0, radius: 2.0, threshold: 255.0 }).apply(&mut out, None);
        assert_eq!(out, img);
    }

    #[test]
    fn edge_detect_finds_edges_only() {
        let img = RgbaImage::from_fn(12, 6, |x, _| if x < 6 { Rgba([0, 0, 0, 255]) } else { Rgba([255, 255, 255, 255]) });
        let mut out = img.clone();
        Filter::EdgeDetect.apply(&mut out, None);
        assert_eq!(out.get_pixel(1, 3).0[0], 0);
        assert_eq!(out.get_pixel(10, 3).0[0], 0);
        assert_eq!(out.get_pixel(6, 3).0[0], 255);
    }

    #[test]
    fn pixelate_makes_uniform_blocks() {
        let img = rand_img(10, 7, 11);
        let mut out = img.clone();
        Filter::Pixelate(Pixelate { size: 4 }).apply(&mut out, None);
        for (x, y, p) in out.enumerate_pixels() {
            assert_eq!(p.0, out.get_pixel(x / 4 * 4, y / 4 * 4).0, "{x},{y}");
        }
    }

    #[test]
    fn vignette_darkens_corners_not_centre() {
        let img = RgbaImage::from_pixel(41, 31, Rgba([180, 180, 180, 255]));
        let mut out = img.clone();
        Filter::Vignette(Vignette { amount: -80.0, ..Default::default() }).apply(&mut out, None);
        assert_eq!(out.get_pixel(20, 15), img.get_pixel(20, 15));
        assert!(out.get_pixel(0, 0).0[0] < 100);
    }

    #[test]
    fn emboss_of_flat_image_is_mid_grey() {
        let mut img = RgbaImage::from_pixel(9, 5, Rgba([10, 200, 60, 77]));
        Filter::Emboss(Emboss::default()).apply(&mut img, None);
        assert!(img.pixels().all(|p| p.0 == [128, 128, 128, 77]));
    }

    #[test]
    fn every_filter_round_trips_through_serde() {
        let mut all = Filter::all_defaults();
        all.push(Filter::RadialZoomBlur(RadialZoomBlur { amount: 33.3, center: (0.1, 0.9) }));
        all.push(Filter::AddNoise(AddNoise { amount: 12.5, monochrome: true, seed: u64::MAX }));
        for f in all {
            let s = serde_json::to_string(&f).unwrap();
            let back: Filter = serde_json::from_str(&s).unwrap();
            assert_eq!(back, f, "{s}");
        }
    }

    #[test]
    #[ignore]
    fn timing_gaussian_50_on_24mp() {
        let mut img = rand_img(6000, 4000, 1);
        let t = std::time::Instant::now();
        blur_gaussian(&mut img, 50.0);
        println!("gaussian r=50 on 6000x4000: {:?}", t.elapsed());
    }
}
