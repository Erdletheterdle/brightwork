//! Colour helpers: sRGB <-> linear light, HSL, luminance, and masked writes.

use image::{GrayImage, RgbaImage};
use std::sync::OnceLock;

fn to_linear_table() -> &'static [f32; 256] {
    static T: OnceLock<[f32; 256]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0.0; 256];
        for (i, v) in t.iter_mut().enumerate() {
            let c = i as f32 / 255.0;
            *v = if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
        }
        t
    })
}

fn to_srgb_table() -> &'static [u8; 4096] {
    static T: OnceLock<[u8; 4096]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u8; 4096];
        for (i, v) in t.iter_mut().enumerate() {
            let c = i as f32 / 4095.0;
            let s = if c <= 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
            *v = (s * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        t
    })
}

/// sRGB byte to linear light 0..1.
#[inline]
pub fn to_linear(v: u8) -> f32 {
    to_linear_table()[v as usize]
}

/// Linear light 0..1 (clamped) to an sRGB byte.
#[inline]
pub fn to_srgb(v: f32) -> u8 {
    to_srgb_table()[(v.clamp(0.0, 1.0) * 4095.0 + 0.5) as usize]
}

#[inline]
pub fn clamp_u8(v: f32) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

/// Rec. 709 luma of sRGB bytes, 0..255.
#[inline]
pub fn luma(r: u8, g: u8, b: u8) -> f32 {
    0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32
}

/// RGB 0..1 to (hue 0..360, saturation 0..1, lightness 0..1).
pub fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if max - min < 1e-6 {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

/// (hue 0..360, saturation 0..1, lightness 0..1) to RGB 0..1.
pub fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    if s <= 0.0 {
        return (l, l, l);
    }
    let h = h.rem_euclid(360.0) / 360.0;
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |mut t: f32| {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    (f(h + 1.0 / 3.0), f(h), f(h - 1.0 / 3.0))
}

/// Keep `edited` only where `mask` selects, blending by the mask's strength; elsewhere restore `original`.
/// Images must be the same size; a missing mask means "everywhere".
pub fn apply_mask(original: &RgbaImage, edited: &mut RgbaImage, mask: Option<&GrayImage>) {
    let Some(mask) = mask else { return };
    assert_eq!(original.dimensions(), edited.dimensions());
    assert_eq!(original.dimensions(), mask.dimensions());
    for ((o, e), m) in original.pixels().zip(edited.pixels_mut()).zip(mask.pixels()) {
        let w = m.0[0] as u32;
        if w == 255 {
            continue;
        }
        for c in 0..4 {
            e.0[c] = ((e.0[c] as u32 * w + o.0[c] as u32 * (255 - w) + 127) / 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_round_trips() {
        for v in 0..=255u8 {
            assert_eq!(to_srgb(to_linear(v)), v);
        }
    }

    #[test]
    fn hsl_round_trips() {
        for &(r, g, b) in &[(1.0, 0.0, 0.0), (0.2, 0.5, 0.9), (0.3, 0.3, 0.3), (0.9, 0.8, 0.1)] {
            let (h, s, l) = rgb_to_hsl(r, g, b);
            let (r2, g2, b2) = hsl_to_rgb(h, s, l);
            assert!((r - r2).abs() < 1e-4 && (g - g2).abs() < 1e-4 && (b - b2).abs() < 1e-4);
        }
    }
}
