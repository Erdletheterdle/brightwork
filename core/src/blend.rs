//! Layer blend modes and source-over compositing (W3C Compositing and Blending Level 1).

use crate::color::{hsl_to_rgb, rgb_to_hsl};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    SoftLight,
    HardLight,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    Add,
    Subtract,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    pub const ALL: [BlendMode; 18] = [
        BlendMode::Normal,
        BlendMode::Multiply,
        BlendMode::Screen,
        BlendMode::Overlay,
        BlendMode::SoftLight,
        BlendMode::HardLight,
        BlendMode::Darken,
        BlendMode::Lighten,
        BlendMode::ColorDodge,
        BlendMode::ColorBurn,
        BlendMode::Add,
        BlendMode::Subtract,
        BlendMode::Difference,
        BlendMode::Exclusion,
        BlendMode::Hue,
        BlendMode::Saturation,
        BlendMode::Color,
        BlendMode::Luminosity,
    ];

    pub fn name(self) -> &'static str {
        match self {
            BlendMode::Normal => "Normal",
            BlendMode::Multiply => "Multiply",
            BlendMode::Screen => "Screen",
            BlendMode::Overlay => "Overlay",
            BlendMode::SoftLight => "Soft light",
            BlendMode::HardLight => "Hard light",
            BlendMode::Darken => "Darken",
            BlendMode::Lighten => "Lighten",
            BlendMode::ColorDodge => "Color dodge",
            BlendMode::ColorBurn => "Color burn",
            BlendMode::Add => "Add",
            BlendMode::Subtract => "Subtract",
            BlendMode::Difference => "Difference",
            BlendMode::Exclusion => "Exclusion",
            BlendMode::Hue => "Hue",
            BlendMode::Saturation => "Saturation",
            BlendMode::Color => "Color",
            BlendMode::Luminosity => "Luminosity",
        }
    }

    /// The blended colour B(backdrop, source), channels 0..1.
    #[inline]
    fn mix(self, b: [f32; 3], s: [f32; 3]) -> [f32; 3] {
        let per = |f: fn(f32, f32) -> f32| [f(b[0], s[0]), f(b[1], s[1]), f(b[2], s[2])];
        match self {
            BlendMode::Normal => s,
            BlendMode::Multiply => per(|b, s| b * s),
            BlendMode::Screen => per(|b, s| b + s - b * s),
            BlendMode::Overlay => per(|b, s| hard_light(s, b)),
            BlendMode::HardLight => per(hard_light),
            BlendMode::SoftLight => per(soft_light),
            BlendMode::Darken => per(f32::min),
            BlendMode::Lighten => per(f32::max),
            BlendMode::ColorDodge => per(|b, s| {
                if b <= 0.0 {
                    0.0
                } else if s >= 1.0 {
                    1.0
                } else {
                    (b / (1.0 - s)).min(1.0)
                }
            }),
            BlendMode::ColorBurn => per(|b, s| {
                if b >= 1.0 {
                    1.0
                } else if s <= 0.0 {
                    0.0
                } else {
                    1.0 - ((1.0 - b) / s).min(1.0)
                }
            }),
            BlendMode::Add => per(|b, s| (b + s).min(1.0)),
            BlendMode::Subtract => per(|b, s| (b - s).max(0.0)),
            BlendMode::Difference => per(|b, s| (b - s).abs()),
            BlendMode::Exclusion => per(|b, s| b + s - 2.0 * b * s),
            BlendMode::Hue => {
                let (h, _, _) = rgb_to_hsl(s[0], s[1], s[2]);
                let (_, sat, _) = rgb_to_hsl(b[0], b[1], b[2]);
                set_lum(hsl(h, sat), lum(b))
            }
            BlendMode::Saturation => {
                let (h, _, _) = rgb_to_hsl(b[0], b[1], b[2]);
                let (_, sat, _) = rgb_to_hsl(s[0], s[1], s[2]);
                set_lum(hsl(h, sat), lum(b))
            }
            BlendMode::Color => set_lum(s, lum(b)),
            BlendMode::Luminosity => set_lum(b, lum(s)),
        }
    }
}

fn hsl(h: f32, s: f32) -> [f32; 3] {
    let (r, g, b) = hsl_to_rgb(h, s, 0.5);
    [r, g, b]
}

#[inline]
fn hard_light(b: f32, s: f32) -> f32 {
    if s <= 0.5 { b * 2.0 * s } else { let t = 2.0 * s - 1.0; b + t - b * t }
}

#[inline]
fn soft_light(b: f32, s: f32) -> f32 {
    if s <= 0.5 {
        b - (1.0 - 2.0 * s) * b * (1.0 - b)
    } else {
        let d = if b <= 0.25 { ((16.0 * b - 12.0) * b + 4.0) * b } else { b.sqrt() };
        b + (2.0 * s - 1.0) * (d - b)
    }
}

#[inline]
fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    let c = [c[0] + d, c[1] + d, c[2] + d];
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut out = c;
    if n < 0.0 {
        for v in &mut out {
            *v = l + (*v - l) * l / (l - n).max(1e-6);
        }
    }
    if x > 1.0 {
        for v in &mut out {
            *v = l + (*v - l) * (1.0 - l) / (x - l).max(1e-6);
        }
    }
    out
}

/// Composite one source pixel over a backdrop pixel, both straight-alpha RGBA8.
/// `opacity` (0..1) scales the source alpha (layer opacity times any masks).
#[inline]
pub fn composite_pixel(backdrop: [u8; 4], source: [u8; 4], opacity: f32, mode: BlendMode) -> [u8; 4] {
    let a_s = source[3] as f32 / 255.0 * opacity;
    if a_s <= 0.0 {
        return backdrop;
    }
    let a_b = backdrop[3] as f32 / 255.0;
    if mode == BlendMode::Normal && a_s >= 1.0 {
        return [source[0], source[1], source[2], 255];
    }
    let cs = [source[0] as f32 / 255.0, source[1] as f32 / 255.0, source[2] as f32 / 255.0];
    let cb = [backdrop[0] as f32 / 255.0, backdrop[1] as f32 / 255.0, backdrop[2] as f32 / 255.0];
    let mixed = if mode == BlendMode::Normal || a_b <= 0.0 { cs } else { mode.mix(cb, cs) };
    let a_o = a_s + a_b * (1.0 - a_s);
    let mut out = [0u8; 4];
    for i in 0..3 {
        // premultiplied result: as*(1-ab)*Cs + as*ab*B + (1-as)*ab*Cb
        let blended = (1.0 - a_b) * cs[i] + a_b * mixed[i];
        let co = a_s * blended + (1.0 - a_s) * a_b * cb[i];
        out[i] = ((co / a_o) * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    out[3] = (a_o * 255.0).round().clamp(0.0, 255.0) as u8;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_opaque_replaces() {
        assert_eq!(composite_pixel([10, 20, 30, 255], [200, 100, 50, 255], 1.0, BlendMode::Normal), [200, 100, 50, 255]);
    }

    #[test]
    fn zero_opacity_keeps_backdrop() {
        for mode in BlendMode::ALL {
            assert_eq!(composite_pixel([10, 20, 30, 255], [200, 100, 50, 255], 0.0, mode), [10, 20, 30, 255]);
        }
    }

    #[test]
    fn half_over_transparent_is_half_alpha_same_colour() {
        let p = composite_pixel([0, 0, 0, 0], [200, 100, 50, 255], 0.5, BlendMode::Multiply);
        assert_eq!(p, [200, 100, 50, 128]);
    }

    #[test]
    fn multiply_white_is_identity_and_screen_black_is_identity() {
        assert_eq!(composite_pixel([90, 120, 30, 255], [255, 255, 255, 255], 1.0, BlendMode::Multiply), [90, 120, 30, 255]);
        assert_eq!(composite_pixel([90, 120, 30, 255], [0, 0, 0, 255], 1.0, BlendMode::Screen), [90, 120, 30, 255]);
        assert_eq!(composite_pixel([90, 120, 30, 255], [90, 120, 30, 255], 1.0, BlendMode::Difference), [0, 0, 0, 255]);
    }

    #[test]
    fn luminosity_of_grey_on_grey_is_grey() {
        let p = composite_pixel([128, 128, 128, 255], [200, 200, 200, 255], 1.0, BlendMode::Luminosity);
        assert!(p[0] == p[1] && p[1] == p[2] && p[0] >= 199);
    }
}
