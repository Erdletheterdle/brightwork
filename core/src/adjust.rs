//! Colour and tone adjustments, plus histogram and auto levels.
//!
//! Every adjustment takes straight sRGB RGBA8 and leaves alpha unchanged. Point operations are
//! baked into 256-entry lookup tables where possible. Parameters are clamped to the documented
//! slider ranges and non-finite values fall back to the default, so no input panics.

use crate::color::{clamp_u8, hsl_to_rgb, luma, rgb_to_hsl, to_linear, to_srgb};
use crate::filter::{blur_plane, sane};
use image::{GrayImage, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// Apply `f` to every pixel (a 4-byte RGBA slice) in parallel rows, blending with `mask`.
fn map_pixels<F>(img: &mut RgbaImage, mask: Option<&GrayImage>, f: F)
where
    F: Fn(&mut [u8]) + Sync + Send,
{
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w == 0 || h == 0 {
        return;
    }
    match mask {
        None => img.par_chunks_mut(w * 4).for_each(|row| row.chunks_exact_mut(4).for_each(&f)),
        Some(m) => {
            let (mw, mh) = (m.width() as usize, m.height() as usize);
            let mraw = m.as_raw();
            img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                for (x, p) in row.chunks_exact_mut(4).enumerate() {
                    let k = if x < mw && y < mh { mraw[y * mw + x] as u32 } else { 0 };
                    if k == 0 {
                        continue;
                    }
                    let orig = [p[0], p[1], p[2], p[3]];
                    f(p);
                    if k < 255 {
                        for c in 0..4 {
                            p[c] = ((p[c] as u32 * k + orig[c] as u32 * (255 - k) + 127) / 255) as u8;
                        }
                    }
                }
            });
        }
    }
}

fn identity_lut() -> [u8; 256] {
    std::array::from_fn(|i| i as u8)
}

fn apply_luts(img: &mut RgbaImage, mask: Option<&GrayImage>, luts: &[[u8; 256]; 3]) {
    map_pixels(img, mask, |p| {
        p[0] = luts[0][p[0] as usize];
        p[1] = luts[1][p[1] as usize];
        p[2] = luts[2][p[2] as usize];
    });
}

/// Which channel a Levels or Curves adjustment acts on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Channel {
    #[default]
    Rgb,
    Red,
    Green,
    Blue,
}

impl Channel {
    fn luts(self, lut: [u8; 256]) -> [[u8; 256]; 3] {
        let id = identity_lut();
        match self {
            Channel::Rgb => [lut; 3],
            Channel::Red => [lut, id, id],
            Channel::Green => [id, lut, id],
            Channel::Blue => [id, id, lut],
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Settings structs
// ---------------------------------------------------------------------------------------------

/// `brightness` -100..100 (an endpoint-preserving gamma curve), `contrast` -100..100
/// (an S-free linear stretch around mid-grey; -100 flattens to grey).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BrightnessContrast {
    pub brightness: f32,
    pub contrast: f32,
}
impl BrightnessContrast {
    pub fn lut(&self) -> [u8; 256] {
        let b = sane(self.brightness, 0.0, -100.0, 100.0) / 100.0;
        let c = sane(self.contrast, 0.0, -100.0, 100.0) / 100.0;
        let exp = 2f32.powf(-1.5 * b);
        let cf = ((c.min(0.98) + 1.0) * std::f32::consts::FRAC_PI_4).tan();
        std::array::from_fn(|i| {
            let v = (i as f32 / 255.0).powf(exp);
            clamp_u8(((v - 0.5) * cf + 0.5) * 255.0)
        })
    }
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        apply_luts(img, mask, &Channel::Rgb.luts(self.lut()));
    }
}

/// Linear-light exposure: `exposure_ev` -5..5 stops, `offset` -0.5..0.5 (added in linear),
/// `gamma` 0.1..9.99 (1 = none; above 1 brightens midtones).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Exposure {
    pub exposure_ev: f32,
    pub offset: f32,
    pub gamma: f32,
}
impl Default for Exposure {
    fn default() -> Self {
        Self { exposure_ev: 0.0, offset: 0.0, gamma: 1.0 }
    }
}
impl Exposure {
    pub fn lut(&self) -> [u8; 256] {
        let gain = 2f32.powf(sane(self.exposure_ev, 0.0, -5.0, 5.0));
        let off = sane(self.offset, 0.0, -0.5, 0.5);
        let inv_g = 1.0 / sane(self.gamma, 1.0, 0.1, 9.99);
        std::array::from_fn(|i| to_srgb((to_linear(i as u8) * gain + off).max(0.0).powf(inv_g)))
    }
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        apply_luts(img, mask, &Channel::Rgb.luts(self.lut()));
    }
}

/// Levels. Inputs and outputs 0..255, `gamma` 0.1..9.99 (above 1 brightens midtones).
/// `out_black > out_white` inverts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Levels {
    pub channel: Channel,
    pub in_black: f32,
    pub in_white: f32,
    pub gamma: f32,
    pub out_black: f32,
    pub out_white: f32,
}
impl Default for Levels {
    fn default() -> Self {
        Self { channel: Channel::Rgb, in_black: 0.0, in_white: 255.0, gamma: 1.0, out_black: 0.0, out_white: 255.0 }
    }
}
impl Levels {
    pub fn lut(&self) -> [u8; 256] {
        let ib = sane(self.in_black, 0.0, 0.0, 255.0);
        let iw = sane(self.in_white, 255.0, 0.0, 255.0);
        let inv_g = 1.0 / sane(self.gamma, 1.0, 0.1, 9.99);
        let ob = sane(self.out_black, 0.0, 0.0, 255.0);
        let ow = sane(self.out_white, 255.0, 0.0, 255.0);
        std::array::from_fn(|i| {
            let v = i as f32;
            let t = if iw > ib {
                ((v - ib) / (iw - ib)).clamp(0.0, 1.0)
            } else if v >= ib {
                1.0
            } else {
                0.0
            };
            clamp_u8(ob + t.powf(inv_g) * (ow - ob))
        })
    }
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        apply_luts(img, mask, &self.channel.luts(self.lut()));
    }
}

/// Curves: control `points` (x, y) in 0..1, joined by a monotone cubic (Fritsch–Carlson) and
/// held flat beyond the end points. Fewer than one valid point is the identity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Curves {
    pub channel: Channel,
    pub points: Vec<(f32, f32)>,
}
impl Default for Curves {
    fn default() -> Self {
        Self { channel: Channel::Rgb, points: vec![(0.0, 0.0), (1.0, 1.0)] }
    }
}
impl Curves {
    /// The curve baked to 256 entries (input byte → output byte), for applying and drawing.
    pub fn lut(&self) -> [u8; 256] {
        let mut p: Vec<(f32, f32)> = self
            .points
            .iter()
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .map(|&(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
            .collect();
        p.sort_by(|a, b| a.0.total_cmp(&b.0));
        p.dedup_by(|b, a| (b.0 - a.0).abs() < 1e-6);
        match p.len() {
            0 => return identity_lut(),
            1 => return [clamp_u8(p[0].1 * 255.0); 256],
            _ => {}
        }
        let n = p.len();
        let delta: Vec<f32> = (0..n - 1).map(|i| (p[i + 1].1 - p[i].1) / (p[i + 1].0 - p[i].0)).collect();
        let mut m = vec![0f32; n];
        m[0] = delta[0];
        m[n - 1] = delta[n - 2];
        for i in 1..n - 1 {
            m[i] = if delta[i - 1] * delta[i] <= 0.0 { 0.0 } else { (delta[i - 1] + delta[i]) / 2.0 };
        }
        for i in 0..n - 1 {
            if delta[i] == 0.0 {
                m[i] = 0.0;
                m[i + 1] = 0.0;
            } else {
                let (a, b) = (m[i] / delta[i], m[i + 1] / delta[i]);
                let s = a * a + b * b;
                if s > 9.0 {
                    let t = 3.0 / s.sqrt();
                    m[i] = t * a * delta[i];
                    m[i + 1] = t * b * delta[i];
                }
            }
        }
        let mut k = 0;
        std::array::from_fn(|i| {
            let x = i as f32 / 255.0;
            let y = if x <= p[0].0 {
                p[0].1
            } else if x >= p[n - 1].0 {
                p[n - 1].1
            } else {
                while x > p[k + 1].0 {
                    k += 1;
                }
                let hseg = p[k + 1].0 - p[k].0;
                let t = (x - p[k].0) / hseg;
                let (t2, t3) = (t * t, t * t * t);
                (2.0 * t3 - 3.0 * t2 + 1.0) * p[k].1
                    + (t3 - 2.0 * t2 + t) * hseg * m[k]
                    + (-2.0 * t3 + 3.0 * t2) * p[k + 1].1
                    + (t3 - t2) * hseg * m[k + 1]
            };
            clamp_u8(y * 255.0)
        })
    }
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        apply_luts(img, mask, &self.channel.luts(self.lut()));
    }
}

/// HSL hue/saturation/lightness. `hue` -180..180 degrees, `saturation` and `lightness`
/// -100..100. With `colorize`, every pixel takes hue = `hue` (mod 360) and saturation
/// (`saturation` + 100) / 200, keeping its lightness.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HueSaturation {
    pub hue: f32,
    pub saturation: f32,
    pub lightness: f32,
    pub colorize: bool,
}
impl HueSaturation {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let hue = sane(self.hue, 0.0, -180.0, 180.0);
        let sat = sane(self.saturation, 0.0, -100.0, 100.0) / 100.0;
        let light = sane(self.lightness, 0.0, -100.0, 100.0) / 100.0;
        let colorize = self.colorize;
        map_pixels(img, mask, |p| {
            let (h, s, l) = rgb_to_hsl(p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0);
            let (h, s) = if colorize {
                (hue.rem_euclid(360.0), (sat + 1.0) / 2.0)
            } else {
                (h + hue, (s * (1.0 + sat)).clamp(0.0, 1.0))
            };
            let l = if light < 0.0 { l * (1.0 + light) } else { l + (1.0 - l) * light };
            let (r, g, b) = hsl_to_rgb(h, s, l);
            p[0] = clamp_u8(r * 255.0);
            p[1] = clamp_u8(g * 255.0);
            p[2] = clamp_u8(b * 255.0);
        });
    }
}

/// `vibrance` -100..100 boosts muted colours more than saturated ones and goes easier on skin
/// (orange) hues; `saturation` -100..100 scales all colour equally.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Vibrance {
    pub vibrance: f32,
    pub saturation: f32,
}
impl Vibrance {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let vib = sane(self.vibrance, 0.0, -100.0, 100.0) / 100.0;
        let sat = sane(self.saturation, 0.0, -100.0, 100.0) / 100.0;
        map_pixels(img, mask, |p| {
            let (r, g, b) = (p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0);
            let (mx, mn) = (r.max(g).max(b), r.min(g).min(b));
            let s = if mx > 0.0 { (mx - mn) / mx } else { 0.0 };
            let mut k = vib * (1.0 - s);
            if vib > 0.0 && r >= g && g >= b && mx > mn {
                let (h, _, _) = rgb_to_hsl(r, g, b);
                let skin = (1.0 - (h - 25.0).abs() / 25.0).max(0.0);
                k *= 1.0 - 0.5 * skin;
            }
            let f = (1.0 + k) * (1.0 + sat);
            let l = luma(p[0], p[1], p[2]) / 255.0;
            for (c, v) in [r, g, b].into_iter().enumerate() {
                p[c] = clamp_u8((l + (v - l) * f) * 255.0);
            }
        });
    }
}

/// Colour balance. Each array is [cyan–red, magenta–green, yellow–blue], each -100..100.
/// `preserve_luminosity` keeps each pixel's HSL lightness.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ColorBalance {
    pub shadows: [f32; 3],
    pub midtones: [f32; 3],
    pub highlights: [f32; 3],
    pub preserve_luminosity: bool,
}
impl ColorBalance {
    /// GIMP's tonal-range weights.
    fn weights(l: f32) -> (f32, f32, f32) {
        let (a, b, scale) = (0.25, 0.333, 0.7);
        let sh = ((l - b) / -a + 0.5).clamp(0.0, 1.0) * scale;
        let mid = ((l - b) / a + 0.5).clamp(0.0, 1.0) * ((l + b - 1.0) / -a + 0.5).clamp(0.0, 1.0) * scale;
        let hi = ((l + b - 1.0) / a + 0.5).clamp(0.0, 1.0) * scale;
        (sh, mid, hi)
    }
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let s = |a: &[f32; 3]| a.map(|v| sane(v, 0.0, -100.0, 100.0) / 100.0);
        let (sh, mid, hi) = (s(&self.shadows), s(&self.midtones), s(&self.highlights));
        let luts: [[f32; 256]; 3] = std::array::from_fn(|c| {
            std::array::from_fn(|i| {
                let v = i as f32 / 255.0;
                let (ws, wm, wh) = Self::weights(v);
                (v + sh[c] * ws + mid[c] * wm + hi[c] * wh).clamp(0.0, 1.0)
            })
        });
        let preserve = self.preserve_luminosity;
        map_pixels(img, mask, |p| {
            let (r, g, b) = (luts[0][p[0] as usize], luts[1][p[1] as usize], luts[2][p[2] as usize]);
            let (r, g, b) = if preserve {
                let (_, _, l0) = rgb_to_hsl(p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0);
                let (h, s, _) = rgb_to_hsl(r, g, b);
                hsl_to_rgb(h, s, l0)
            } else {
                (r, g, b)
            };
            p[0] = clamp_u8(r * 255.0);
            p[1] = clamp_u8(g * 255.0);
            p[2] = clamp_u8(b * 255.0);
        });
    }
}

/// White balance in linear light, luminance-normalised. `temperature` -100..100 (positive
/// warmer), `tint` -100..100 (positive magenta, negative green).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WhiteBalance {
    pub temperature: f32,
    pub tint: f32,
}
impl WhiteBalance {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let t = sane(self.temperature, 0.0, -100.0, 100.0) / 100.0;
        let ti = sane(self.tint, 0.0, -100.0, 100.0) / 100.0;
        let gains = [2f32.powf(0.5 * t), 2f32.powf(-0.4 * ti), 2f32.powf(-0.5 * t)];
        let norm = 0.2126 * gains[0] + 0.7152 * gains[1] + 0.0722 * gains[2];
        let luts: [[u8; 256]; 3] =
            std::array::from_fn(|c| std::array::from_fn(|i| to_srgb(to_linear(i as u8) * gains[c] / norm)));
        apply_luts(img, mask, &luts);
    }
}

/// Shadows/highlights from a blurred-luminance base. `shadows` 0..100 lifts dark regions,
/// `highlights` 0..100 pulls down bright regions. Gains are applied in linear light.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ShadowsHighlights {
    pub shadows: f32,
    pub highlights: f32,
}
impl ShadowsHighlights {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let s = sane(self.shadows, 0.0, 0.0, 100.0) / 100.0;
        let hl = sane(self.highlights, 0.0, 0.0, 100.0) / 100.0;
        let (w, h) = (img.width() as usize, img.height() as usize);
        if w == 0 || h == 0 {
            return;
        }
        let mut base: Vec<f32> = img.as_raw().par_chunks(4).map(|p| luma(p[0], p[1], p[2]) / 255.0).collect();
        blur_plane(&mut base, w, h, (w.max(h) as f32 * 0.03).clamp(1.0, 100.0));
        let (mw, mh, mraw) = match mask {
            Some(m) => (m.width() as usize, m.height() as usize, Some(m.as_raw())),
            None => (0, 0, None),
        };
        img.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
            for (x, p) in row.chunks_exact_mut(4).enumerate() {
                let k = match mraw {
                    Some(m) if x < mw && y < mh => m[y * mw + x] as u32,
                    Some(_) => 0,
                    None => 255,
                };
                if k == 0 {
                    continue;
                }
                let b = base[y * w + x];
                let ms = ((0.6 - b) / 0.6).clamp(0.0, 1.0).powi(2);
                let mhl = ((b - 0.4) / 0.6).clamp(0.0, 1.0).powi(2);
                let gain = 2f32.powf(2.0 * s * ms - 1.5 * hl * mhl);
                for c in 0..3 {
                    let e = to_srgb(to_linear(p[c]) * gain) as u32;
                    p[c] = ((e * k + p[c] as u32 * (255 - k) + 127) / 255) as u8;
                }
            }
        });
    }
}

/// Black & white conversion with hue-range weights in percent, each -200..300.
/// Defaults are Photoshop's: red 40, yellow 60, green 40, cyan 60, blue 20, magenta 80.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlackWhite {
    pub red: f32,
    pub yellow: f32,
    pub green: f32,
    pub cyan: f32,
    pub blue: f32,
    pub magenta: f32,
}
impl Default for BlackWhite {
    fn default() -> Self {
        Self { red: 40.0, yellow: 60.0, green: 40.0, cyan: 60.0, blue: 20.0, magenta: 80.0 }
    }
}
impl BlackWhite {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let s = |v: f32, d: f32| sane(v, d, -200.0, 300.0) / 100.0;
        let (wr, wy, wg) = (s(self.red, 40.0), s(self.yellow, 60.0), s(self.green, 40.0));
        let (wc, wb, wm) = (s(self.cyan, 60.0), s(self.blue, 20.0), s(self.magenta, 80.0));
        map_pixels(img, mask, |p| {
            let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
            // min + (max − mid)·primary + (mid − min)·secondary
            let v = if r >= g && g >= b {
                b + (r - g) * wr + (g - b) * wy
            } else if r >= b && b >= g {
                g + (r - b) * wr + (b - g) * wm
            } else if g >= r && r >= b {
                b + (g - r) * wg + (r - b) * wy
            } else if g >= b && b >= r {
                r + (g - b) * wg + (b - r) * wc
            } else if b >= r && r >= g {
                g + (b - r) * wb + (r - g) * wm
            } else {
                r + (b - g) * wb + (g - r) * wc
            };
            let v = clamp_u8(v);
            p[..3].fill(v);
        });
    }
}

/// Pixels with luma at or above `level` (0..255) become white, the rest black.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Threshold {
    pub level: f32,
}
impl Default for Threshold {
    fn default() -> Self {
        Self { level: 128.0 }
    }
}
impl Threshold {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let level = sane(self.level, 128.0, 0.0, 255.0);
        map_pixels(img, mask, |p| {
            let v = if luma(p[0], p[1], p[2]) >= level { 255 } else { 0 };
            p[..3].fill(v);
        });
    }
}

/// Reduce each channel to `levels` (2..255) evenly spaced values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Posterize {
    pub levels: u32,
}
impl Default for Posterize {
    fn default() -> Self {
        Self { levels: 4 }
    }
}
impl Posterize {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let n = (self.levels.clamp(2, 255) - 1) as f32;
        let lut = std::array::from_fn(|i| clamp_u8((i as f32 / 255.0 * n).round() / n * 255.0));
        apply_luts(img, mask, &Channel::Rgb.luts(lut));
    }
}

/// Classic sepia tone, `amount` 0..100 (0 = unchanged).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sepia {
    pub amount: f32,
}
impl Sepia {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let a = sane(self.amount, 0.0, 0.0, 100.0) / 100.0;
        const M: [[f32; 3]; 3] = [[0.393, 0.769, 0.189], [0.349, 0.686, 0.168], [0.272, 0.534, 0.131]];
        map_pixels(img, mask, |p| {
            let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
            for c in 0..3 {
                let s = M[c][0] * r + M[c][1] * g + M[c][2] * b;
                p[c] = clamp_u8(p[c] as f32 + (s - p[c] as f32) * a);
            }
        });
    }
}

/// Channel mixer. Each output row is [from red, from green, from blue, constant], in percent
/// (sources typically -200..200, constant -100..100). With `monochrome`, the `red` row is used
/// for all three outputs, giving grey.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChannelMixer {
    pub red: [f32; 4],
    pub green: [f32; 4],
    pub blue: [f32; 4],
    pub monochrome: bool,
}
impl Default for ChannelMixer {
    fn default() -> Self {
        Self { red: [100.0, 0.0, 0.0, 0.0], green: [0.0, 100.0, 0.0, 0.0], blue: [0.0, 0.0, 100.0, 0.0], monochrome: false }
    }
}
impl ChannelMixer {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let row = |r: &[f32; 4], d: [f32; 4]| -> [f32; 4] {
            std::array::from_fn(|i| sane(r[i], d[i], -1000.0, 1000.0) / 100.0)
        };
        let def = Self::default();
        let red = row(&self.red, def.red);
        let rows = if self.monochrome {
            [red; 3]
        } else {
            [red, row(&self.green, def.green), row(&self.blue, def.blue)]
        };
        map_pixels(img, mask, |p| {
            let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
            for c in 0..3 {
                let m = rows[c];
                p[c] = clamp_u8(m[0] * r + m[1] * g + m[2] * b + m[3] * 255.0);
            }
        });
    }
}

/// Gradient map: each pixel's Rec. 709 luma (0..1) picks a colour from a ramp of `stops`
/// (position 0..1, sRGB colour), interpolated linearly in sRGB and held flat beyond the end
/// stops. `reverse` flips the ramp. No valid stops falls back to black → white.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradientMap {
    pub stops: Vec<(f32, [u8; 3])>,
    pub reverse: bool,
}
impl Default for GradientMap {
    fn default() -> Self {
        Self { stops: vec![(0.0, [0, 0, 0]), (1.0, [255, 255, 255])], reverse: false }
    }
}
impl GradientMap {
    /// The ramp baked to 256 entries, indexed by rounded luma.
    pub fn lut(&self) -> [[u8; 3]; 256] {
        let mut s: Vec<(f32, [u8; 3])> =
            self.stops.iter().filter(|(p, _)| p.is_finite()).map(|&(p, c)| (p.clamp(0.0, 1.0), c)).collect();
        s.sort_by(|a, b| a.0.total_cmp(&b.0)); // stable: equal positions keep their order
        if s.is_empty() {
            s = Self::default().stops;
        }
        std::array::from_fn(|i| {
            let t = i as f32 / 255.0;
            let t = if self.reverse { 1.0 - t } else { t };
            let k = s.partition_point(|st| st.0 <= t);
            if k == 0 {
                return s[0].1;
            }
            if k == s.len() {
                return s[k - 1].1;
            }
            let (a, b) = (s[k - 1], s[k]);
            let f = if b.0 > a.0 { (t - a.0) / (b.0 - a.0) } else { 1.0 };
            std::array::from_fn(|c| clamp_u8(a.1[c] as f32 + (b.1[c] as f32 - a.1[c] as f32) * f))
        })
    }
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let lut = self.lut();
        map_pixels(img, mask, |p| {
            let c = lut[clamp_u8(luma(p[0], p[1], p[2])) as usize];
            p[..3].copy_from_slice(&c);
        });
    }
}

/// Photo filter: light passes through a coloured filter. In linear light each channel is
/// multiplied by the filter colour, mixed in by `density` (0..100). With `preserve_luminosity`
/// the result is rescaled to the pixel's original luminance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PhotoFilter {
    pub color: [u8; 3],
    pub density: f32,
    pub preserve_luminosity: bool,
}
impl Default for PhotoFilter {
    /// Photoshop's "Warming Filter (85)" at 25%.
    fn default() -> Self {
        Self { color: [236, 138, 0], density: 25.0, preserve_luminosity: true }
    }
}
impl PhotoFilter {
    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        let d = sane(self.density, 25.0, 0.0, 100.0) / 100.0;
        let gains: [f32; 3] = std::array::from_fn(|c| 1.0 - d + d * to_linear(self.color[c]));
        if !self.preserve_luminosity {
            let luts: [[u8; 256]; 3] = std::array::from_fn(|c| std::array::from_fn(|i| to_srgb(to_linear(i as u8) * gains[c])));
            apply_luts(img, mask, &luts);
            return;
        }
        const Y: [f32; 3] = [0.2126, 0.7152, 0.0722];
        map_pixels(img, mask, |p| {
            let lin: [f32; 3] = std::array::from_fn(|c| to_linear(p[c]));
            let y0: f32 = (0..3).map(|c| Y[c] * lin[c]).sum();
            let out: [f32; 3] = std::array::from_fn(|c| lin[c] * gains[c]);
            let y1: f32 = (0..3).map(|c| Y[c] * out[c]).sum();
            let k = if y1 > 1e-6 { y0 / y1 } else { 1.0 };
            for c in 0..3 {
                p[c] = to_srgb(out[c] * k);
            }
        });
    }
}

// ---------------------------------------------------------------------------------------------
// The Adjustment enum
// ---------------------------------------------------------------------------------------------

/// A colour or tone adjustment with its settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Adjustment {
    BrightnessContrast(BrightnessContrast),
    Exposure(Exposure),
    Levels(Levels),
    Curves(Curves),
    HueSaturation(HueSaturation),
    Vibrance(Vibrance),
    ColorBalance(ColorBalance),
    WhiteBalance(WhiteBalance),
    ShadowsHighlights(ShadowsHighlights),
    BlackWhite(BlackWhite),
    Invert,
    Threshold(Threshold),
    Posterize(Posterize),
    Sepia(Sepia),
    ChannelMixer(ChannelMixer),
    Desaturate,
    GradientMap(GradientMap),
    PhotoFilter(PhotoFilter),
}

impl Adjustment {
    /// Every variant with default settings, in menu order.
    pub fn all_defaults() -> Vec<Adjustment> {
        vec![
            Adjustment::BrightnessContrast(Default::default()),
            Adjustment::Exposure(Default::default()),
            Adjustment::Levels(Default::default()),
            Adjustment::Curves(Default::default()),
            Adjustment::HueSaturation(Default::default()),
            Adjustment::Vibrance(Default::default()),
            Adjustment::ColorBalance(Default::default()),
            Adjustment::WhiteBalance(Default::default()),
            Adjustment::ShadowsHighlights(Default::default()),
            Adjustment::BlackWhite(Default::default()),
            Adjustment::Invert,
            Adjustment::Threshold(Default::default()),
            Adjustment::Posterize(Default::default()),
            Adjustment::Sepia(Default::default()),
            Adjustment::ChannelMixer(Default::default()),
            Adjustment::Desaturate,
            Adjustment::GradientMap(Default::default()),
            Adjustment::PhotoFilter(Default::default()),
        ]
    }

    /// True when each output pixel depends only on the same input pixel, so the adjustment can
    /// be applied to any piece of an image (a row, a tile) with the same result as to the whole.
    pub fn is_per_pixel(&self) -> bool {
        match self {
            Adjustment::ShadowsHighlights(_) => false,
            Adjustment::BrightnessContrast(_)
            | Adjustment::Exposure(_)
            | Adjustment::Levels(_)
            | Adjustment::Curves(_)
            | Adjustment::HueSaturation(_)
            | Adjustment::Vibrance(_)
            | Adjustment::ColorBalance(_)
            | Adjustment::WhiteBalance(_)
            | Adjustment::BlackWhite(_)
            | Adjustment::Invert
            | Adjustment::Threshold(_)
            | Adjustment::Posterize(_)
            | Adjustment::Sepia(_)
            | Adjustment::ChannelMixer(_)
            | Adjustment::Desaturate
            | Adjustment::GradientMap(_)
            | Adjustment::PhotoFilter(_) => true,
        }
    }

    pub fn apply(&self, img: &mut RgbaImage, mask: Option<&GrayImage>) {
        match self {
            Adjustment::BrightnessContrast(a) => a.apply(img, mask),
            Adjustment::Exposure(a) => a.apply(img, mask),
            Adjustment::Levels(a) => a.apply(img, mask),
            Adjustment::Curves(a) => a.apply(img, mask),
            Adjustment::HueSaturation(a) => a.apply(img, mask),
            Adjustment::Vibrance(a) => a.apply(img, mask),
            Adjustment::ColorBalance(a) => a.apply(img, mask),
            Adjustment::WhiteBalance(a) => a.apply(img, mask),
            Adjustment::ShadowsHighlights(a) => a.apply(img, mask),
            Adjustment::BlackWhite(a) => a.apply(img, mask),
            Adjustment::Invert => map_pixels(img, mask, |p| {
                p[0] = 255 - p[0];
                p[1] = 255 - p[1];
                p[2] = 255 - p[2];
            }),
            Adjustment::Threshold(a) => a.apply(img, mask),
            Adjustment::Posterize(a) => a.apply(img, mask),
            Adjustment::Sepia(a) => a.apply(img, mask),
            Adjustment::ChannelMixer(a) => a.apply(img, mask),
            Adjustment::Desaturate => map_pixels(img, mask, |p| {
                let v = clamp_u8(luma(p[0], p[1], p[2]));
                p[..3].fill(v);
            }),
            Adjustment::GradientMap(a) => a.apply(img, mask),
            Adjustment::PhotoFilter(a) => a.apply(img, mask),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Adjustment::BrightnessContrast(_) => "Brightness/Contrast",
            Adjustment::Exposure(_) => "Exposure",
            Adjustment::Levels(_) => "Levels",
            Adjustment::Curves(_) => "Curves",
            Adjustment::HueSaturation(_) => "Hue/Saturation",
            Adjustment::Vibrance(_) => "Vibrance",
            Adjustment::ColorBalance(_) => "Color Balance",
            Adjustment::WhiteBalance(_) => "White Balance",
            Adjustment::ShadowsHighlights(_) => "Shadows/Highlights",
            Adjustment::BlackWhite(_) => "Black & White",
            Adjustment::Invert => "Invert",
            Adjustment::Threshold(_) => "Threshold",
            Adjustment::Posterize(_) => "Posterize",
            Adjustment::Sepia(_) => "Sepia",
            Adjustment::ChannelMixer(_) => "Channel Mixer",
            Adjustment::Desaturate => "Desaturate",
            Adjustment::GradientMap(_) => "Gradient Map",
            Adjustment::PhotoFilter(_) => "Photo Filter",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Histogram and auto levels
// ---------------------------------------------------------------------------------------------

/// Counts per value for R, G, B and Rec. 709 luma (indices 0..4).
pub fn histogram(img: &RgbaImage) -> [[u32; 256]; 4] {
    let w = img.width() as usize;
    if w == 0 || img.height() == 0 {
        return [[0; 256]; 4];
    }
    img.as_raw()
        .par_chunks(w * 4)
        .fold(
            || [[0u32; 256]; 4],
            |mut h, row| {
                for p in row.chunks_exact(4) {
                    h[0][p[0] as usize] += 1;
                    h[1][p[1] as usize] += 1;
                    h[2][p[2] as usize] += 1;
                    h[3][clamp_u8(luma(p[0], p[1], p[2])) as usize] += 1;
                }
                h
            },
        )
        .reduce(
            || [[0u32; 256]; 4],
            |mut a, b| {
                for c in 0..4 {
                    for i in 0..256 {
                        a[c][i] += b[c][i];
                    }
                }
                a
            },
        )
}

/// Master-channel Levels that clip 0.1% of the combined R, G and B values at each end.
/// Empty or single-valued images give the default (identity) Levels.
pub fn auto_levels(img: &RgbaImage) -> Levels {
    let h = histogram(img);
    let combined: Vec<u64> = (0..256).map(|i| h[0][i] as u64 + h[1][i] as u64 + h[2][i] as u64).collect();
    let total: u64 = combined.iter().sum();
    if total == 0 {
        return Levels::default();
    }
    let clip = total as f64 * 0.001;
    let mut cum = 0u64;
    let lo = (0..256).find(|&i| {
        cum += combined[i];
        cum as f64 > clip
    });
    let mut cum = 0u64;
    let hi = (0..256).rev().find(|&i| {
        cum += combined[i];
        cum as f64 > clip
    });
    match (lo, hi) {
        (Some(lo), Some(hi)) if hi > lo => Levels { in_black: lo as f32, in_white: hi as f32, ..Levels::default() },
        _ => Levels::default(),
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
        let mut s = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        RgbaImage::from_fn(w, h, |_, _| {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let v = s >> 24;
            Rgba([v as u8, (v >> 8) as u8, (v >> 16) as u8, (v >> 32) as u8 | 1])
        })
    }

    /// Every grey level plus random colours, non-square.
    fn test_img() -> RgbaImage {
        let mut img = rand_img(32, 13, 4);
        for i in 0..256u32 {
            img.put_pixel(i % 32, i / 32, Rgba([i as u8, i as u8, i as u8, 200]));
        }
        img
    }

    fn max_diff(a: &RgbaImage, b: &RgbaImage) -> u8 {
        a.as_raw().iter().zip(b.as_raw()).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
    }

    fn neutral() -> Vec<Adjustment> {
        vec![
            Adjustment::BrightnessContrast(Default::default()),
            Adjustment::Exposure(Default::default()),
            Adjustment::Levels(Default::default()),
            Adjustment::Curves(Default::default()),
            Adjustment::HueSaturation(Default::default()),
            Adjustment::Vibrance(Default::default()),
            Adjustment::ColorBalance(Default::default()),
            Adjustment::ColorBalance(ColorBalance { preserve_luminosity: true, ..Default::default() }),
            Adjustment::WhiteBalance(Default::default()),
            Adjustment::ShadowsHighlights(Default::default()),
            Adjustment::Sepia(Default::default()),
            Adjustment::ChannelMixer(Default::default()),
        ]
    }

    #[test]
    fn neutral_defaults_are_identity() {
        let img = test_img();
        for a in neutral() {
            let mut out = img.clone();
            a.apply(&mut out, None);
            assert!(max_diff(&img, &out) <= 1, "{} changed the image by {}", a.name(), max_diff(&img, &out));
        }
    }

    #[test]
    fn alpha_is_never_changed() {
        let img = test_img();
        let mut all = Adjustment::all_defaults();
        all.push(Adjustment::Exposure(Exposure { exposure_ev: 2.0, offset: 0.1, gamma: 2.0 }));
        all.push(Adjustment::ShadowsHighlights(ShadowsHighlights { shadows: 80.0, highlights: 80.0 }));
        for a in all {
            let mut out = img.clone();
            a.apply(&mut out, None);
            assert!(out.pixels().zip(img.pixels()).all(|(o, i)| o.0[3] == i.0[3]), "{}", a.name());
        }
    }

    #[test]
    fn invert_twice_is_identity() {
        let img = test_img();
        let mut out = img.clone();
        Adjustment::Invert.apply(&mut out, None);
        assert_eq!(out.get_pixel(0, 0).0[..3], [255, 255, 255]);
        Adjustment::Invert.apply(&mut out, None);
        assert_eq!(out, img);
    }

    #[test]
    fn curves_identity_and_monotone() {
        assert_eq!(Curves::default().lut(), identity_lut());
        let c = Curves { channel: Channel::Rgb, points: vec![(1.0, 1.0), (0.0, 0.0)] };
        assert_eq!(c.lut(), identity_lut(), "points out of order");
        // Steep then flat: a natural cubic would overshoot; Fritsch–Carlson must stay monotone.
        let c = Curves { channel: Channel::Rgb, points: vec![(0.0, 0.0), (0.5, 0.9), (0.6, 0.95), (1.0, 1.0)] };
        let l = c.lut();
        assert!(l.windows(2).all(|w| w[0] <= w[1]), "{l:?}");
        assert!(l[128].abs_diff(clamp_u8(0.9 * 255.0)) <= 2, "passes through (0.5, 0.9): {}", l[128]);
        // Held flat outside the end points.
        let c = Curves { channel: Channel::Rgb, points: vec![(0.2, 0.3), (0.8, 0.7)] };
        let l = c.lut();
        assert_eq!(l[0], clamp_u8(0.3 * 255.0));
        assert_eq!(l[255], clamp_u8(0.7 * 255.0));
        // Degenerate inputs.
        for pts in [vec![], vec![(0.5, 0.5)], vec![(0.5, 0.2), (0.5, 0.8)], vec![(f32::NAN, 0.0), (0.3, f32::INFINITY)]] {
            let _ = Curves { channel: Channel::Rgb, points: pts }.lut();
        }
    }

    #[test]
    fn curves_single_channel_only_touches_it() {
        let img = test_img();
        let mut out = img.clone();
        Curves { channel: Channel::Green, points: vec![(0.0, 1.0), (1.0, 0.0)] }.apply(&mut out, None);
        for (o, i) in out.pixels().zip(img.pixels()) {
            assert_eq!((o.0[0], o.0[2]), (i.0[0], i.0[2]));
            assert_eq!(o.0[1], 255 - i.0[1]);
        }
    }

    #[test]
    fn levels_maps_inputs_to_ends() {
        let l = Levels { in_black: 50.0, in_white: 200.0, ..Default::default() };
        let lut = l.lut();
        assert_eq!(lut[50], 0);
        assert_eq!(lut[30], 0);
        assert_eq!(lut[200], 255);
        assert_eq!(lut[230], 255);
        assert_eq!(lut[125], 128);
        let g = Levels { gamma: 2.0, ..Default::default() }.lut();
        assert!(g[64] > 64, "gamma > 1 brightens midtones");
        // Red only.
        let img = test_img();
        let mut out = img.clone();
        Levels { channel: Channel::Red, in_black: 50.0, in_white: 200.0, ..Default::default() }.apply(&mut out, None);
        for (o, i) in out.pixels().zip(img.pixels()) {
            assert_eq!(o.0[0], lut[i.0[0] as usize]);
            assert_eq!(o.0[1..], i.0[1..]);
        }
        // Crossed inputs must not panic.
        let _ = Levels { in_black: 200.0, in_white: 50.0, ..Default::default() }.lut();
    }

    #[test]
    fn exposure_one_stop_doubles_linear_light() {
        let lut = Exposure { exposure_ev: 1.0, ..Default::default() }.lut();
        for i in [10u8, 50, 100, 150] {
            let expect = to_srgb(to_linear(i) * 2.0);
            assert!(lut[i as usize].abs_diff(expect) <= 1);
        }
        assert_eq!(lut[255], 255);
    }

    #[test]
    fn brightness_contrast_directions() {
        let b = BrightnessContrast { brightness: 50.0, contrast: 0.0 }.lut();
        assert!(b[100] > 100 && b[0] == 0 && b[255] == 255);
        let c = BrightnessContrast { brightness: 0.0, contrast: 50.0 }.lut();
        assert!(c[64] < 64 && c[192] > 192);
        let c = BrightnessContrast { brightness: 0.0, contrast: -100.0 }.lut();
        assert!(c.iter().all(|&v| v.abs_diff(128) <= 1));
    }

    #[test]
    fn hue_saturation_rotates_and_desaturates() {
        let mut img = RgbaImage::from_pixel(3, 2, Rgba([255, 0, 0, 255]));
        HueSaturation { hue: 120.0, ..Default::default() }.apply(&mut img, None);
        assert_eq!(img.get_pixel(0, 0).0, [0, 255, 0, 255]);
        HueSaturation { saturation: -100.0, ..Default::default() }.apply(&mut img, None);
        let p = img.get_pixel(1, 1).0;
        assert!(p[0] == p[1] && p[1] == p[2]);
        let mut grey = RgbaImage::from_pixel(2, 2, Rgba([128, 128, 128, 255]));
        HueSaturation { hue: -60.0, saturation: 50.0, lightness: 0.0, colorize: true }.apply(&mut grey, None);
        let p = grey.get_pixel(0, 0).0;
        assert!(p[0] > p[1] && p[2] > p[1], "colorize at hue 300 should be magenta, got {p:?}");
    }

    #[test]
    fn vibrance_boosts_muted_more_than_saturated() {
        let muted = [140u8, 120, 110];
        let vivid = [40u8, 60, 230];
        let mut img = RgbaImage::new(2, 1);
        img.put_pixel(0, 0, Rgba([muted[0], muted[1], muted[2], 255]));
        img.put_pixel(1, 0, Rgba([vivid[0], vivid[1], vivid[2], 255]));
        let orig = img.clone();
        Vibrance { vibrance: 100.0, saturation: 0.0 }.apply(&mut img, None);
        let spread = |p: &Rgba<u8>| p.0[..3].iter().max().unwrap() - p.0[..3].iter().min().unwrap();
        let gain = |x| spread(img.get_pixel(x, 0)) as f32 / spread(orig.get_pixel(x, 0)) as f32;
        assert!(gain(0) > gain(1) && gain(1) >= 1.0, "{} vs {}", gain(0), gain(1));
    }

    #[test]
    fn grey_stays_grey_for_bw_desaturate_and_mono_mixer() {
        let img = test_img();
        for a in [
            Adjustment::BlackWhite(Default::default()),
            Adjustment::BlackWhite(BlackWhite { red: 300.0, yellow: -200.0, green: 0.0, cyan: 150.0, blue: -50.0, magenta: 10.0 }),
            Adjustment::Desaturate,
            Adjustment::ChannelMixer(ChannelMixer { monochrome: true, red: [30.0, 59.0, 11.0, 0.0], ..Default::default() }),
        ] {
            let mut out = img.clone();
            a.apply(&mut out, None);
            for (x, y, p) in out.enumerate_pixels() {
                assert!(p.0[0] == p.0[1] && p.0[1] == p.0[2], "{} not grey", a.name());
                let i = img.get_pixel(x, y).0;
                if i[0] == i[1] && i[1] == i[2] && !matches!(a, Adjustment::ChannelMixer(_)) {
                    assert!(p.0[0].abs_diff(i[0]) <= 1, "{} moved grey {}", a.name(), i[0]);
                }
            }
        }
        // Photoshop defaults: pure red → 40%, yellow → 60%.
        let mut img = RgbaImage::from_fn(2, 1, |x, _| if x == 0 { Rgba([255, 0, 0, 255]) } else { Rgba([255, 255, 0, 255]) });
        BlackWhite::default().apply(&mut img, None);
        assert_eq!(img.get_pixel(0, 0).0[0], 102);
        assert_eq!(img.get_pixel(1, 0).0[0], 153);
    }

    #[test]
    fn white_balance_warms_and_keeps_luminance() {
        let mut img = RgbaImage::from_pixel(2, 2, Rgba([128, 128, 128, 255]));
        WhiteBalance { temperature: 60.0, tint: 0.0 }.apply(&mut img, None);
        let p = img.get_pixel(0, 0).0;
        assert!(p[0] > p[2]);
        let y = 0.2126 * to_linear(p[0]) + 0.7152 * to_linear(p[1]) + 0.0722 * to_linear(p[2]);
        assert!((y - to_linear(128)).abs() < 0.01);
    }

    #[test]
    fn shadows_highlights_lift_shadows_and_pull_highlights() {
        let img = RgbaImage::from_fn(40, 20, |x, _| if x < 20 { Rgba([30, 30, 30, 255]) } else { Rgba([235, 235, 235, 255]) });
        let mut out = img.clone();
        ShadowsHighlights { shadows: 100.0, highlights: 0.0 }.apply(&mut out, None);
        assert!(out.get_pixel(2, 10).0[0] > 30);
        assert_eq!(out.get_pixel(38, 10).0[0], 235);
        let mut out = img.clone();
        ShadowsHighlights { shadows: 0.0, highlights: 100.0 }.apply(&mut out, None);
        assert!(out.get_pixel(38, 10).0[0] < 235);
        assert_eq!(out.get_pixel(2, 10).0[0], 30);
    }

    #[test]
    fn color_balance_shifts_the_right_range() {
        let img = RgbaImage::from_fn(2, 1, |x, _| if x == 0 { Rgba([40, 40, 40, 255]) } else { Rgba([220, 220, 220, 255]) });
        let mut out = img.clone();
        ColorBalance { shadows: [60.0, 0.0, 0.0], ..Default::default() }.apply(&mut out, None);
        assert!(out.get_pixel(0, 0).0[0] > 40, "shadow got redder");
        assert!(out.get_pixel(1, 0).0[0].abs_diff(220) <= 1, "highlight untouched");
    }

    #[test]
    fn threshold_and_posterize() {
        let img = test_img();
        let mut out = img.clone();
        Threshold { level: 100.0 }.apply(&mut out, None);
        for (o, i) in out.pixels().zip(img.pixels()) {
            let expect = if luma(i.0[0], i.0[1], i.0[2]) >= 100.0 { 255 } else { 0 };
            assert_eq!(o.0[..3], [expect; 3]);
        }
        let mut out = img.clone();
        Posterize { levels: 2 }.apply(&mut out, None);
        assert!(out.pixels().all(|p| p.0[..3].iter().all(|&v| v == 0 || v == 255)));
        let mut out = img.clone();
        Posterize { levels: 255 }.apply(&mut out, None);
        assert!(max_diff(&out, &img) <= 1);
    }

    #[test]
    fn sepia_full_matches_matrix() {
        let mut img = RgbaImage::from_pixel(1, 1, Rgba([100, 150, 201, 255]));
        Sepia { amount: 100.0 }.apply(&mut img, None);
        assert_eq!(img.get_pixel(0, 0).0, [193, 172, 134, 255]);
    }

    #[test]
    fn histogram_counts_and_auto_levels() {
        let img = RgbaImage::from_fn(30, 7, |x, _| {
            let v = 50 + (x * 150 / 29) as u8;
            Rgba([v, v, v, 255])
        });
        let h = histogram(&img);
        for c in 0..4 {
            assert_eq!(h[c].iter().sum::<u32>(), 210);
        }
        assert_eq!(h[0][50], 7);
        assert_eq!(h[3][200], 7);
        let l = auto_levels(&img);
        assert_eq!((l.in_black, l.in_white), (50.0, 200.0));
        // Solid and empty images give the identity.
        assert_eq!(auto_levels(&RgbaImage::from_pixel(4, 3, Rgba([9, 9, 9, 255]))), Levels::default());
        assert_eq!(auto_levels(&RgbaImage::new(0, 0)), Levels::default());
        assert_eq!(histogram(&RgbaImage::new(0, 5)), [[0; 256]; 4]);
        // Outliers are clipped: one stray pixel in 10 000 is beyond 0.1%.
        let mut big = RgbaImage::from_pixel(100, 100, Rgba([100, 100, 100, 255]));
        for x in 0..100 {
            big.put_pixel(x, 0, Rgba([60, 60, 60, 255]));
            big.put_pixel(x, 1, Rgba([180, 180, 180, 255]));
        }
        big.put_pixel(5, 5, Rgba([0, 0, 0, 255]));
        big.put_pixel(6, 6, Rgba([255, 255, 255, 255]));
        let l = auto_levels(&big);
        assert_eq!((l.in_black, l.in_white), (60.0, 180.0));
    }

    #[test]
    fn zero_mask_changes_nothing_and_half_mask_changes_half() {
        let img = test_img();
        let (w, h) = img.dimensions();
        let zero = GrayImage::new(w, h);
        let half = GrayImage::from_fn(w, h, |x, _| Luma([if x < w / 2 { 255 } else { 0 }]));
        let mid = GrayImage::from_pixel(w, h, Luma([128]));
        for a in [
            Adjustment::Invert,
            Adjustment::Levels(Levels { in_black: 40.0, ..Default::default() }),
            Adjustment::ShadowsHighlights(ShadowsHighlights { shadows: 70.0, highlights: 30.0 }),
            Adjustment::HueSaturation(HueSaturation { hue: 90.0, ..Default::default() }),
        ] {
            let mut out = img.clone();
            a.apply(&mut out, Some(&zero));
            assert_eq!(out, img, "{}", a.name());

            let mut full = img.clone();
            a.apply(&mut full, None);
            let mut out = img.clone();
            a.apply(&mut out, Some(&half));
            for (x, y, p) in out.enumerate_pixels() {
                let expect = if x < w / 2 { full.get_pixel(x, y) } else { img.get_pixel(x, y) };
                assert_eq!(p, expect, "{} at {x},{y}", a.name());
            }
            let mut out = img.clone();
            a.apply(&mut out, Some(&mid));
            let mut expect = full.clone();
            crate::color::apply_mask(&img, &mut expect, Some(&mid));
            assert_eq!(out, expect, "{}: partial mask differs from color::apply_mask", a.name());
        }
        // Invert under a 50% mask: every channel lands near the middle.
        let mut out = img.clone();
        Adjustment::Invert.apply(&mut out, Some(&mid));
        assert!(out.pixels().all(|p| p.0[..3].iter().all(|&v| v.abs_diff(128) <= 1)));
    }

    #[test]
    fn no_panic_on_tiny_shapes_and_extreme_params() {
        let mut all = Adjustment::all_defaults();
        for &x in &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1e9, 0.0, 1e9] {
            all.push(Adjustment::BrightnessContrast(BrightnessContrast { brightness: x, contrast: x }));
            all.push(Adjustment::BrightnessContrast(BrightnessContrast { brightness: -x, contrast: x }));
            all.push(Adjustment::Exposure(Exposure { exposure_ev: x, offset: x, gamma: x }));
            all.push(Adjustment::Levels(Levels { channel: Channel::Blue, in_black: x, in_white: -x, gamma: x, out_black: x, out_white: -x }));
            all.push(Adjustment::Curves(Curves { channel: Channel::Red, points: vec![(x, x), (-x, x), (0.5, x)] }));
            all.push(Adjustment::HueSaturation(HueSaturation { hue: x, saturation: x, lightness: x, colorize: true }));
            all.push(Adjustment::HueSaturation(HueSaturation { hue: x, saturation: -x, lightness: -x, colorize: false }));
            all.push(Adjustment::Vibrance(Vibrance { vibrance: x, saturation: -x }));
            all.push(Adjustment::ColorBalance(ColorBalance { shadows: [x; 3], midtones: [-x; 3], highlights: [x; 3], preserve_luminosity: true }));
            all.push(Adjustment::WhiteBalance(WhiteBalance { temperature: x, tint: -x }));
            all.push(Adjustment::ShadowsHighlights(ShadowsHighlights { shadows: x, highlights: x }));
            all.push(Adjustment::BlackWhite(BlackWhite { red: x, yellow: -x, green: x, cyan: x, blue: x, magenta: x }));
            all.push(Adjustment::Threshold(Threshold { level: x }));
            all.push(Adjustment::Sepia(Sepia { amount: x }));
            all.push(Adjustment::ChannelMixer(ChannelMixer { red: [x; 4], green: [-x; 4], blue: [x; 4], monochrome: false }));
            all.push(Adjustment::GradientMap(GradientMap { stops: vec![(x, [1, 2, 3]), (-x, [200, 100, 0]), (0.5, [9, 9, 9])], reverse: true }));
            all.push(Adjustment::PhotoFilter(PhotoFilter { color: [0, 0, 0], density: x, preserve_luminosity: true }));
            all.push(Adjustment::PhotoFilter(PhotoFilter { color: [255, 0, 9], density: -x, preserve_luminosity: false }));
        }
        all.push(Adjustment::GradientMap(GradientMap { stops: vec![], reverse: false }));
        all.push(Adjustment::GradientMap(GradientMap { stops: vec![(0.3, [10, 20, 30])], reverse: false }));
        all.push(Adjustment::GradientMap(GradientMap { stops: vec![(0.5, [0, 0, 0]), (0.5, [255, 255, 255])], reverse: false }));
        for n in [0, 1, 2, 255, 256, u32::MAX] {
            all.push(Adjustment::Posterize(Posterize { levels: n }));
        }
        for (w, h) in [(0, 0), (0, 4), (4, 0), (1, 1), (1, 6), (6, 1)] {
            for a in &all {
                let mut img = rand_img(w, h, 3);
                a.apply(&mut img, None);
                a.apply(&mut img, Some(&GrayImage::from_pixel(w, h, Luma([77]))));
            }
            let img = rand_img(w, h, 3);
            let _ = histogram(&img);
            let l = auto_levels(&img);
            l.apply(&mut img.clone(), None);
        }
    }

    #[test]
    fn every_adjustment_round_trips_through_serde() {
        let mut all = Adjustment::all_defaults();
        all.push(Adjustment::Curves(Curves { channel: Channel::Blue, points: vec![(0.0, 0.1), (0.33, 0.7), (1.0, 0.9)] }));
        all.push(Adjustment::Levels(Levels { channel: Channel::Green, in_black: 12.5, in_white: 240.0, gamma: 1.7, out_black: 3.0, out_white: 250.0 }));
        all.push(Adjustment::ColorBalance(ColorBalance { shadows: [1.5, -2.0, 3.0], midtones: [0.1; 3], highlights: [-99.9; 3], preserve_luminosity: true }));
        all.push(Adjustment::GradientMap(GradientMap { stops: vec![(0.0, [1, 2, 3]), (0.4, [200, 10, 0]), (1.0, [5, 250, 6])], reverse: true }));
        all.push(Adjustment::PhotoFilter(PhotoFilter { color: [0, 100, 255], density: 60.5, preserve_luminosity: false }));
        for a in all {
            let s = serde_json::to_string(&a).unwrap();
            let back: Adjustment = serde_json::from_str(&s).unwrap();
            assert_eq!(back, a, "{s}");
        }
    }

    /// Non-trivial settings for every adjustment kind.
    fn non_trivial() -> Vec<Adjustment> {
        vec![
            Adjustment::BrightnessContrast(BrightnessContrast { brightness: 30.0, contrast: 40.0 }),
            Adjustment::Exposure(Exposure { exposure_ev: 1.2, offset: 0.02, gamma: 1.3 }),
            Adjustment::Levels(Levels { channel: Channel::Green, in_black: 20.0, in_white: 220.0, gamma: 1.4, out_black: 5.0, out_white: 250.0 }),
            Adjustment::Curves(Curves { channel: Channel::Rgb, points: vec![(0.0, 0.1), (0.4, 0.6), (1.0, 0.9)] }),
            Adjustment::HueSaturation(HueSaturation { hue: 40.0, saturation: 30.0, lightness: -10.0, colorize: false }),
            Adjustment::Vibrance(Vibrance { vibrance: 60.0, saturation: -20.0 }),
            Adjustment::ColorBalance(ColorBalance { shadows: [20.0, 0.0, -10.0], midtones: [0.0, 15.0, 0.0], highlights: [-5.0, 0.0, 30.0], preserve_luminosity: true }),
            Adjustment::WhiteBalance(WhiteBalance { temperature: 40.0, tint: -20.0 }),
            Adjustment::ShadowsHighlights(ShadowsHighlights { shadows: 80.0, highlights: 60.0 }),
            Adjustment::BlackWhite(BlackWhite { red: 120.0, yellow: -30.0, ..Default::default() }),
            Adjustment::Invert,
            Adjustment::Threshold(Threshold { level: 90.0 }),
            Adjustment::Posterize(Posterize { levels: 5 }),
            Adjustment::Sepia(Sepia { amount: 70.0 }),
            Adjustment::ChannelMixer(ChannelMixer { red: [80.0, 30.0, -10.0, 5.0], ..Default::default() }),
            Adjustment::Desaturate,
            Adjustment::GradientMap(GradientMap { stops: vec![(0.0, [20, 0, 80]), (0.5, [250, 60, 0]), (1.0, [255, 255, 160])], reverse: false }),
            Adjustment::PhotoFilter(PhotoFilter { color: [0, 90, 255], density: 60.0, preserve_luminosity: true }),
        ]
    }

    fn row_by_row(a: &Adjustment, img: &RgbaImage) -> RgbaImage {
        let (w, h) = img.dimensions();
        let mut out = RgbaImage::new(w, h);
        for y in 0..h {
            let mut row = image::imageops::crop_imm(img, 0, y, w, 1).to_image();
            a.apply(&mut row, None);
            image::imageops::replace(&mut out, &row, 0, y as i64);
        }
        out
    }

    #[test]
    fn per_pixel_adjustments_match_row_by_row() {
        let list = non_trivial();
        for d in Adjustment::all_defaults() {
            assert!(
                list.iter().any(|a| std::mem::discriminant(a) == std::mem::discriminant(&d)),
                "{} missing from non_trivial()",
                d.name()
            );
        }
        // Some structure so neighbourhood operations really differ between rows.
        let mut img = test_img();
        for x in 0..16 {
            for y in 0..13 {
                img.put_pixel(x, y, Rgba([20, 25, 30, 255]));
            }
        }
        for a in &list {
            let mut whole = img.clone();
            a.apply(&mut whole, None);
            assert_ne!(whole, img, "{} should change the image", a.name());
            let rows = row_by_row(a, &img);
            if a.is_per_pixel() {
                assert_eq!(whole, rows, "{} claims to be per-pixel", a.name());
            } else {
                assert_ne!(whole, rows, "{} is not per-pixel, so rows should differ", a.name());
            }
        }
        assert!(!Adjustment::ShadowsHighlights(Default::default()).is_per_pixel());
    }

    #[test]
    fn gradient_map_maps_luma_to_the_ramp() {
        let img = test_img();
        // Default black → white is a luma desaturate.
        let mut out = img.clone();
        GradientMap::default().apply(&mut out, None);
        let mut des = img.clone();
        Adjustment::Desaturate.apply(&mut des, None);
        assert!(max_diff(&out, &des) <= 1);
        // Reverse is the inverse.
        let mut rev = img.clone();
        GradientMap { reverse: true, ..Default::default() }.apply(&mut rev, None);
        for (r, o) in rev.pixels().zip(out.pixels()) {
            assert!((255 - r.0[0]).abs_diff(o.0[0]) <= 1);
            assert_eq!(r.0[3], o.0[3]);
        }
        // Three stops, out of order: black, red at mid, yellow at the top.
        let g = GradientMap { stops: vec![(1.0, [255, 255, 0]), (0.0, [0, 0, 0]), (0.5, [255, 0, 0])], reverse: false };
        let lut = g.lut();
        assert_eq!(lut[0], [0, 0, 0]);
        assert_eq!(lut[255], [255, 255, 0]);
        assert!(lut[64][0].abs_diff(128) <= 1 && lut[64][1] == 0);
        assert!(lut[191][0] == 255 && lut[191][1].abs_diff(127) <= 2);
        // Held flat outside the end stops; a single stop is a solid colour.
        let g = GradientMap { stops: vec![(0.25, [10, 20, 30]), (0.75, [200, 100, 50])], reverse: false }.lut();
        assert_eq!((g[0], g[255]), ([10, 20, 30], [200, 100, 50]));
        let g = GradientMap { stops: vec![(0.3, [7, 8, 9])], reverse: false }.lut();
        assert!(g.iter().all(|c| *c == [7, 8, 9]));
    }

    #[test]
    fn photo_filter_tints_and_keeps_luminance() {
        let y = |p: [u8; 4]| 0.2126 * to_linear(p[0]) + 0.7152 * to_linear(p[1]) + 0.0722 * to_linear(p[2]);
        let grey = Rgba([128u8, 128, 128, 200]);
        let mut img = RgbaImage::from_pixel(3, 2, grey);
        PhotoFilter::default().apply(&mut img, None);
        let p = img.get_pixel(0, 0).0;
        assert!(p[0] > p[1] && p[1] > p[2], "warm: {p:?}");
        assert!((y(p) - y(grey.0)).abs() < 0.01, "luminance kept");
        assert_eq!(p[3], 200);
        // Cooling filter without preserving luminosity darkens and turns blue.
        let mut img = RgbaImage::from_pixel(2, 2, grey);
        PhotoFilter { color: [0, 90, 255], density: 80.0, preserve_luminosity: false }.apply(&mut img, None);
        let p = img.get_pixel(1, 1).0;
        assert!(p[2] > p[0] && y(p) < y(grey.0), "{p:?}");
        // Density 0 is the identity; more density is a stronger tint.
        let img = test_img();
        let mut out = img.clone();
        PhotoFilter { density: 0.0, ..Default::default() }.apply(&mut out, None);
        assert!(max_diff(&out, &img) <= 1);
        let warmth = |d: f32| {
            let mut i = RgbaImage::from_pixel(1, 1, grey);
            PhotoFilter { density: d, ..Default::default() }.apply(&mut i, None);
            let p = i.get_pixel(0, 0).0;
            p[0] as i32 - p[2] as i32
        };
        assert!(warmth(10.0) < warmth(50.0) && warmth(50.0) < warmth(100.0));
    }
}
