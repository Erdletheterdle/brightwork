//! Layer styles (drop shadow, glows, stroke, colour overlay) rendered from a layer's pixels.
//!
//! Every effect is a grey mask derived from the layer's alpha (shifted, spread with a distance
//! transform, blurred with [`crate::filter::blur_gray`]) plus a colour. The result is built in one
//! parallel pass per pixel, bottom to top:
//!
//! 1. below the layer: drop shadows, then outer glows, then outside strokes (src-over);
//! 2. the layer itself;
//! 3. clipped to the layer (colour only, alpha untouched): colour overlays, inner glows, inner
//!    shadows, inside strokes;
//! 4. centre strokes, src-over on top.
//!
//! Within each group, effects keep their list order. Opacities are 0..1 like `Layer::opacity`;
//! a colour's own alpha multiplies in as well. Beyond the canvas edge the layer counts as
//! continuing (shadows and glows are clamped there), except for strokes, which treat it as empty.

use crate::blend::{composite_pixel, BlendMode};
use crate::filter::{blur_gray, sane};
use crate::shapes::{edt, stroke_coverage, StrokePosition};
use image::{GrayImage, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// One layer style. `opacity` 0..1; `size` 0..250 px is how far a blur reaches (a Gaussian
/// with sigma = size / 3); `spread` 0..100 is the percentage of `size` that grows the matte
/// solid before blurring (a choke for inner shadows); `distance` is in px and `angle_deg` is
/// the light's direction (0 = from the right, 90 = from above), shadows fall the other way.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum LayerEffect {
    DropShadow { color: [u8; 4], opacity: f32, angle_deg: f32, distance: f32, size: f32, spread: f32 },
    OuterGlow { color: [u8; 4], opacity: f32, size: f32, spread: f32 },
    InnerShadow { color: [u8; 4], opacity: f32, angle_deg: f32, distance: f32, size: f32, spread: f32 },
    InnerGlow { color: [u8; 4], opacity: f32, size: f32 },
    /// `width` 0..250 px along the layer's 50% alpha edge.
    Stroke { color: [u8; 4], width: f32, position: StrokePosition },
    ColorOverlay { color: [u8; 4], opacity: f32 },
}

impl Default for LayerEffect {
    fn default() -> Self {
        LayerEffect::DropShadow { color: [0, 0, 0, 255], opacity: 0.75, angle_deg: 120.0, distance: 5.0, size: 5.0, spread: 0.0 }
    }
}

impl LayerEffect {
    /// Every kind with sensible starting settings, in menu order.
    pub fn all_defaults() -> Vec<LayerEffect> {
        vec![
            LayerEffect::default(),
            LayerEffect::OuterGlow { color: [255, 255, 190, 255], opacity: 0.75, size: 10.0, spread: 0.0 },
            LayerEffect::InnerShadow { color: [0, 0, 0, 255], opacity: 0.75, angle_deg: 120.0, distance: 5.0, size: 5.0, spread: 0.0 },
            LayerEffect::InnerGlow { color: [255, 255, 190, 255], opacity: 0.75, size: 10.0 },
            LayerEffect::Stroke { color: [0, 0, 0, 255], width: 3.0, position: StrokePosition::Outside },
            LayerEffect::ColorOverlay { color: [255, 0, 0, 255], opacity: 1.0 },
        ]
    }

    pub fn name(&self) -> &'static str {
        match self {
            LayerEffect::DropShadow { .. } => "Drop Shadow",
            LayerEffect::OuterGlow { .. } => "Outer Glow",
            LayerEffect::InnerShadow { .. } => "Inner Shadow",
            LayerEffect::InnerGlow { .. } => "Inner Glow",
            LayerEffect::Stroke { .. } => "Stroke",
            LayerEffect::ColorOverlay { .. } => "Color Overlay",
        }
    }
}

/// An effect in a layer's style list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectEntry {
    pub effect: LayerEffect,
    pub enabled: bool,
}

impl Default for EffectEntry {
    fn default() -> Self {
        EffectEntry { effect: LayerEffect::default(), enabled: true }
    }
}

fn opacity(v: f32) -> f32 {
    sane(v, 1.0, 0.0, 1.0)
}
fn size(v: f32) -> f32 {
    sane(v, 0.0, 0.0, 250.0)
}
fn spread(v: f32) -> f32 {
    sane(v, 0.0, 0.0, 100.0) / 100.0
}
fn distance(v: f32) -> f32 {
    sane(v, 0.0, 0.0, 30_000.0)
}
fn width(v: f32) -> f32 {
    sane(v, 0.0, 0.0, 250.0)
}

/// Whole-pixel shadow offset for a light at `angle_deg` (y down; shadow away from the light).
fn offset(angle_deg: f32, dist: f32) -> (i64, i64) {
    let a = sane(angle_deg, 120.0, -1e6, 1e6).to_radians();
    ((-a.cos() * dist).round() as i64, (a.sin() * dist).round() as i64)
}

fn alpha_of(pixels: &RgbaImage) -> GrayImage {
    let (w, h) = pixels.dimensions();
    let raw: Vec<u8> = pixels.as_raw().par_chunks_exact(4).map(|p| p[3]).collect();
    GrayImage::from_raw(w, h, raw).expect("size matches")
}

/// The alpha (or its inverse), moved by `off` with clamped edges, grown by `size * spread`
/// and blurred by what is left of `size`.
fn soft_mask(alpha: &GrayImage, invert: bool, off: (i64, i64), size: f32, spread: f32) -> GrayImage {
    let (w, h) = (alpha.width() as usize, alpha.height() as usize);
    let src = alpha.as_raw();
    let mut m = GrayImage::new(w as u32, h as u32);
    m.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let sy = (y as i64 - off.1).clamp(0, h as i64 - 1) as usize;
        let srow = &src[sy * w..(sy + 1) * w];
        for (x, o) in row.iter_mut().enumerate() {
            let v = srow[(x as i64 - off.0).clamp(0, w as i64 - 1) as usize];
            *o = if invert { 255 - v } else { v };
        }
    });
    let r = size * spread;
    if r > 0.0 {
        let seed: Vec<bool> = m.as_raw().par_iter().map(|&v| v >= 128).collect();
        let d = edt(&seed, w, h);
        m.par_iter_mut().zip(d.par_iter()).for_each(|(v, &d)| {
            let g = ((r + 1.0 - d).clamp(0.0, 1.0) * 255.0).round() as u8;
            *v = (*v).max(g);
        });
    }
    blur_gray(&mut m, (size - r) / 3.0);
    m
}

/// How far outside the layer's opaque pixels these effects can reach, in pixels.
pub fn reach(effects: &[EffectEntry]) -> u32 {
    effects
        .iter()
        .filter(|e| e.enabled)
        .map(|e| match &e.effect {
            LayerEffect::DropShadow { distance: d, size: s, .. } => distance(*d) + size(*s) + 2.0,
            LayerEffect::OuterGlow { size: s, .. } => size(*s) + 2.0,
            LayerEffect::Stroke { width: w, position, .. } => match position {
                StrokePosition::Outside => width(*w) + 2.0,
                StrokePosition::Centre => width(*w) / 2.0 + 2.0,
                StrokePosition::Inside => 0.0,
            },
            LayerEffect::InnerShadow { .. } | LayerEffect::InnerGlow { .. } | LayerEffect::ColorOverlay { .. } => 0.0,
        })
        .fold(0.0f32, f32::max)
        .ceil() as u32
}

/// The layer as it looks with its effects, same size as `pixels`. See the module docs for the
/// stacking order.
pub fn render(pixels: &RgbaImage, effects: &[EffectEntry]) -> RgbaImage {
    let (w, h) = pixels.dimensions();
    let on: Vec<&LayerEffect> = effects.iter().filter(|e| e.enabled).map(|e| &e.effect).collect();
    if on.is_empty() || w == 0 || h == 0 {
        return pixels.clone();
    }
    let alpha = alpha_of(pixels);

    // (mask, colour, strength). `None` mask means everywhere.
    type Layer = (Option<GrayImage>, [u8; 4], f32);
    let mut below: Vec<Layer> = Vec::new();
    let mut tint: Vec<Layer> = Vec::new();
    let mut over: Vec<Layer> = Vec::new();
    // Strokes follow the 50% alpha edge. An outside stroke also fills under the layer's
    // half-opaque fringe (no see-through seam); an inside one also covers the faint fringe
    // (clipped by alpha later anyway).
    let stroke = |c: [u8; 4], wd: f32, p: StrokePosition| {
        let mut m = stroke_coverage(&alpha, width(wd), p).0;
        if p != StrokePosition::Centre && width(wd) > 0.0 {
            let outside = p == StrokePosition::Outside;
            m.par_iter_mut().zip(alpha.as_raw().par_iter()).for_each(|(v, &a)| {
                if a > 0 && (a >= 128) == outside {
                    *v = 255;
                }
            });
        }
        (Some(m), c, 1.0)
    };

    for e in &on {
        if let LayerEffect::DropShadow { color, opacity: o, angle_deg, distance: d, size: s, spread: sp } = e {
            below.push((Some(soft_mask(&alpha, false, offset(*angle_deg, distance(*d)), size(*s), spread(*sp))), *color, opacity(*o)));
        }
    }
    for e in &on {
        if let LayerEffect::OuterGlow { color, opacity: o, size: s, spread: sp } = e {
            below.push((Some(soft_mask(&alpha, false, (0, 0), size(*s), spread(*sp))), *color, opacity(*o)));
        }
    }
    for e in &on {
        match e {
            LayerEffect::Stroke { color, width: wd, position: p @ StrokePosition::Outside } => below.push(stroke(*color, *wd, *p)),
            LayerEffect::Stroke { color, width: wd, position: p @ StrokePosition::Centre } => over.push(stroke(*color, *wd, *p)),
            _ => {}
        }
    }
    for e in &on {
        if let LayerEffect::ColorOverlay { color, opacity: o } = e {
            tint.push((None, *color, opacity(*o)));
        }
    }
    for e in &on {
        if let LayerEffect::InnerGlow { color, opacity: o, size: s } = e {
            tint.push((Some(soft_mask(&alpha, true, (0, 0), size(*s), 0.0)), *color, opacity(*o)));
        }
    }
    for e in &on {
        if let LayerEffect::InnerShadow { color, opacity: o, angle_deg, distance: d, size: s, spread: sp } = e {
            tint.push((Some(soft_mask(&alpha, true, offset(*angle_deg, distance(*d)), size(*s), spread(*sp))), *color, opacity(*o)));
        }
    }
    for e in &on {
        if let LayerEffect::Stroke { color, width: wd, position: p @ StrokePosition::Inside } = e {
            tint.push(stroke(*color, *wd, *p));
        }
    }
    // Drop effects that can never show.
    for list in [&mut below, &mut tint, &mut over] {
        list.retain(|(_, c, k)| c[3] > 0 && *k > 0.0);
    }

    let mut out = RgbaImage::new(w, h);
    let wu = w as usize;
    let src = pixels.as_raw();
    let strength = |m: &Option<GrayImage>, i: usize| m.as_ref().map_or(1.0, |m| m.as_raw()[i] as f32 / 255.0);
    out.par_chunks_mut(wu * 4).enumerate().for_each(|(y, row)| {
        for x in 0..wu {
            let i = y * wu + x;
            let s = &src[i * 4..i * 4 + 4];
            let mut top = [s[0], s[1], s[2], s[3]];
            if top[3] > 0 {
                for (m, c, k) in &tint {
                    let t = strength(m, i) * k * c[3] as f32 / 255.0;
                    if t > 0.0 {
                        for ch in 0..3 {
                            top[ch] = (top[ch] as f32 + (c[ch] as f32 - top[ch] as f32) * t).round() as u8;
                        }
                    }
                }
            }
            for (m, c, k) in &over {
                top = composite_pixel(top, *c, strength(m, i) * k, BlendMode::Normal);
            }
            let px = if below.is_empty() || top[3] == 255 {
                top
            } else {
                let mut b = [0u8; 4];
                for (m, c, k) in &below {
                    b = composite_pixel(b, *c, strength(m, i) * k, BlendMode::Normal);
                }
                composite_pixel(b, top, 1.0, BlendMode::Normal)
            };
            row[x * 4..x * 4 + 4].copy_from_slice(&px);
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const BLACK: [u8; 4] = [0, 0, 0, 255];

    /// An opaque blue square at 20..40 on an 80×80 transparent layer.
    fn square() -> RgbaImage {
        RgbaImage::from_fn(80, 80, |x, y| if (20..40).contains(&x) && (20..40).contains(&y) { Rgba(BLUE) } else { Rgba([0; 4]) })
    }
    fn one(effect: LayerEffect) -> Vec<EffectEntry> {
        vec![EffectEntry { effect, enabled: true }]
    }
    fn px(img: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
        img.get_pixel(x, y).0
    }
    fn shadow(angle_deg: f32) -> LayerEffect {
        LayerEffect::DropShadow { color: BLACK, opacity: 1.0, angle_deg, distance: 10.0, size: 0.0, spread: 0.0 }
    }

    #[test]
    fn no_or_disabled_effects_return_the_input() {
        let img = square();
        assert_eq!(render(&img, &[]), img);
        let all: Vec<EffectEntry> = LayerEffect::all_defaults().into_iter().map(|effect| EffectEntry { effect, enabled: false }).collect();
        assert_eq!(render(&img, &all), img);
        assert_eq!(reach(&all), 0);
        assert_eq!(render(&RgbaImage::new(0, 0), &one(shadow(90.0))).dimensions(), (0, 0));
    }

    #[test]
    fn drop_shadow_falls_away_from_the_light() {
        let img = square();
        // Light from above: shadow below.
        let out = render(&img, &one(shadow(90.0)));
        assert_eq!(px(&out, 30, 45), BLACK);
        assert_eq!(px(&out, 30, 15), [0; 4]);
        assert_eq!(px(&out, 30, 30), BLUE, "layer stays on top");
        assert_eq!(px(&out, 45, 30), [0; 4]);
        // Light from the right: shadow to the left. 120° (Photoshop's default): down and right.
        let out = render(&img, &one(shadow(0.0)));
        assert_eq!((px(&out, 15, 30), px(&out, 45, 30)), (BLACK, [0; 4]));
        let out = render(&img, &one(shadow(120.0)));
        assert_eq!((px(&out, 43, 47), px(&out, 17, 13)), (BLACK, [0; 4]));
        // Opacity and blur soften it.
        let out = render(&img, &one(LayerEffect::DropShadow { color: BLACK, opacity: 0.5, angle_deg: 90.0, distance: 10.0, size: 8.0, spread: 0.0 }));
        assert!(px(&out, 30, 40)[3].abs_diff(128) <= 2, "{:?}", px(&out, 30, 40));
        let a = |y| px(&out, 30, y)[3];
        assert!(a(49) > a(51) && a(51) > a(53) && a(53) > 0 && a(60) == 0, "blurred tail");
        // Spread makes the edge harder.
        let soft = render(&img, &one(LayerEffect::DropShadow { color: BLACK, opacity: 1.0, angle_deg: 90.0, distance: 0.0, size: 10.0, spread: 0.0 }));
        let hard = render(&img, &one(LayerEffect::DropShadow { color: BLACK, opacity: 1.0, angle_deg: 90.0, distance: 0.0, size: 10.0, spread: 80.0 }));
        assert!(px(&hard, 30, 44)[3] > px(&soft, 30, 44)[3]);
        assert!(px(&hard, 30, 50)[3] < 10 && px(&hard, 30, 42)[3] == 255);
    }

    #[test]
    fn outer_glow_is_outside_only() {
        let img = square();
        let out = render(&img, &one(LayerEffect::OuterGlow { color: [255, 255, 0, 255], opacity: 1.0, size: 6.0, spread: 0.0 }));
        for (x, y, p) in out.enumerate_pixels() {
            let inside = (20..40).contains(&x) && (20..40).contains(&y);
            if inside {
                assert_eq!(p.0, BLUE);
            } else if x.abs_diff(30) > 20 || y.abs_diff(30) > 20 {
                assert_eq!(p.0[3], 0, "{x},{y} beyond reach");
            }
        }
        let p = px(&out, 18, 30);
        assert!(p[3] > 30 && p[0] == 255 && p[1] == 255 && p[2] == 0, "{p:?}");
    }

    #[test]
    fn strokes_inside_centre_outside() {
        let img = square();
        let red = [255, 0, 0, 255];
        let row = |o: &RgbaImage| (15..26).map(|x| px(o, x, 30)).collect::<Vec<_>>();
        let (n, r, b) = ([0u8; 4], red, BLUE);
        let out = render(&img, &one(LayerEffect::Stroke { color: red, width: 3.0, position: StrokePosition::Inside }));
        assert_eq!(row(&out), [n, n, n, n, n, r, r, r, b, b, b]);
        let out = render(&img, &one(LayerEffect::Stroke { color: red, width: 3.0, position: StrokePosition::Outside }));
        assert_eq!(row(&out), [n, n, r, r, r, b, b, b, b, b, b]);
        let out = render(&img, &one(LayerEffect::Stroke { color: red, width: 4.0, position: StrokePosition::Centre }));
        assert_eq!(row(&out), [n, n, n, r, r, r, r, b, b, b, b]);
    }

    #[test]
    fn colour_overlay_keeps_alpha() {
        let img = RgbaImage::from_fn(10, 10, |x, y| Rgba([x as u8 * 20, y as u8 * 20, 9, (x * 25 + y) as u8]));
        let out = render(&img, &one(LayerEffect::ColorOverlay { color: [10, 200, 30, 255], opacity: 1.0 }));
        for (o, i) in out.pixels().zip(img.pixels()) {
            assert_eq!(o.0[3], i.0[3]);
            if i.0[3] > 0 {
                assert_eq!(o.0[..3], [10, 200, 30]);
            }
        }
        let half = render(&img, &one(LayerEffect::ColorOverlay { color: [255, 255, 255, 255], opacity: 0.5 }));
        let p = (px(&half, 0, 9), px(&img, 0, 9));
        assert_eq!((p.0[0], p.0[3]), (128, p.1[3]));
    }

    #[test]
    fn inner_effects_stay_inside_and_keep_alpha() {
        let img = square();
        let out = render(&img, &one(LayerEffect::InnerShadow { color: BLACK, opacity: 1.0, angle_deg: 90.0, distance: 5.0, size: 0.0, spread: 0.0 }));
        assert_eq!(px(&out, 30, 22), BLACK, "shadow along the top inside edge");
        assert_eq!(px(&out, 30, 37), BLUE, "not along the bottom");
        assert_eq!(px(&out, 30, 18), [0; 4]);
        assert!(out.pixels().zip(img.pixels()).all(|(o, i)| o.0[3] == i.0[3]));

        let out = render(&img, &one(LayerEffect::InnerGlow { color: [255, 255, 255, 255], opacity: 1.0, size: 4.0 }));
        assert!(px(&out, 20, 30)[0] > 60 && px(&out, 23, 30)[0] < px(&out, 20, 30)[0], "edge glows: {:?}", px(&out, 20, 30));
        assert_eq!(px(&out, 30, 30), BLUE, "centre untouched");
        assert!(out.pixels().zip(img.pixels()).all(|(o, i)| o.0[3] == i.0[3]));
    }

    #[test]
    fn stacking_order() {
        let img = square();
        let fx = vec![
            EffectEntry { effect: LayerEffect::ColorOverlay { color: [0, 255, 0, 255], opacity: 1.0 }, enabled: true },
            EffectEntry { effect: LayerEffect::Stroke { color: [255, 0, 0, 255], width: 2.0, position: StrokePosition::Inside }, enabled: true },
            EffectEntry { effect: shadow(90.0), enabled: true },
            EffectEntry { effect: LayerEffect::OuterGlow { color: [255, 255, 255, 255], opacity: 1.0, size: 0.0, spread: 0.0 }, enabled: false },
        ];
        let out = render(&img, &fx);
        assert_eq!(px(&out, 20, 30), [255, 0, 0, 255], "inside stroke above the overlay");
        assert_eq!(px(&out, 30, 30), [0, 255, 0, 255], "overlay above the layer");
        assert_eq!(px(&out, 30, 45), BLACK, "shadow below");
    }

    #[test]
    fn nothing_changes_beyond_reach() {
        let img = RgbaImage::from_fn(200, 200, |x, y| {
            let d = ((x as f32 - 100.0).powi(2) + (y as f32 - 100.0).powi(2)).sqrt();
            Rgba([200, 50, 50, ((20.0 - d).clamp(0.0, 1.0) * 255.0) as u8])
        });
        let fx: Vec<EffectEntry> = vec![
            LayerEffect::DropShadow { color: BLACK, opacity: 1.0, angle_deg: 33.0, distance: 17.0, size: 12.0, spread: 50.0 },
            LayerEffect::OuterGlow { color: [255, 255, 255, 255], opacity: 1.0, size: 25.0, spread: 90.0 },
            LayerEffect::OuterGlow { color: [255, 255, 255, 255], opacity: 1.0, size: 70.0, spread: 0.0 },
            LayerEffect::Stroke { color: BLACK, width: 9.0, position: StrokePosition::Outside },
            LayerEffect::Stroke { color: BLACK, width: 30.0, position: StrokePosition::Centre },
            LayerEffect::InnerShadow { color: BLACK, opacity: 1.0, angle_deg: 0.0, distance: 50.0, size: 40.0, spread: 30.0 },
            LayerEffect::InnerGlow { color: BLACK, opacity: 1.0, size: 50.0 },
        ]
        .into_iter()
        .map(|effect| EffectEntry { effect, enabled: true })
        .collect();
        for i in 0..fx.len() {
            let list = &fx[i..i + 1];
            let r = reach(list) as f32;
            let out = render(&img, list);
            for (x, y, p) in out.enumerate_pixels() {
                // Opaque bounds: the disc of radius 20 around (100, 100).
                let outside = (x as f32 + 0.5 - 100.0).abs().max((y as f32 + 0.5 - 100.0).abs()) - 20.0;
                if outside > r {
                    assert_eq!(p.0[3], 0, "{} reached {x},{y} beyond {r}", list[0].effect.name());
                }
            }
        }
        assert_eq!(reach(&fx), 72);
    }

    #[test]
    fn strokes_have_no_seam_on_soft_edges() {
        // Anti-aliased disc of radius 20.
        let img = RgbaImage::from_fn(80, 80, |x, y| {
            let d = ((x as f32 + 0.5 - 40.0).powi(2) + (y as f32 + 0.5 - 40.0).powi(2)).sqrt();
            Rgba([0, 0, 255, ((20.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8])
        });
        let out = render(&img, &one(LayerEffect::Stroke { color: [255, 0, 0, 255], width: 4.0, position: StrokePosition::Outside }));
        // Along several rays from the centre the result stays opaque until past the stroke.
        for k in 0..16 {
            let a = k as f32 * std::f32::consts::TAU / 16.0;
            for r in 0..23 {
                let (x, y) = (40.0 + a.cos() * r as f32, 40.0 + a.sin() * r as f32);
                assert_eq!(out.get_pixel(x as u32, y as u32).0[3], 255, "ray {k} r {r}");
            }
        }
        let out = render(&img, &one(LayerEffect::Stroke { color: [255, 0, 0, 255], width: 3.0, position: StrokePosition::Inside }));
        for (o, i) in out.pixels().zip(img.pixels()) {
            assert_eq!(o.0[3], i.0[3]);
            if i.0[3] > 0 && i.0[3] < 255 {
                assert_eq!(o.0[..3], [255, 0, 0], "fringe takes the inside stroke colour");
            }
        }
    }

    #[test]
    fn hostile_parameters_do_not_panic() {
        let img = square();
        for x in [f32::NAN, f32::INFINITY, -1e9, 1e9, 0.0] {
            let fx: Vec<EffectEntry> = vec![
                LayerEffect::DropShadow { color: BLACK, opacity: x, angle_deg: x, distance: x, size: x, spread: x },
                LayerEffect::OuterGlow { color: BLACK, opacity: x, size: x, spread: x },
                LayerEffect::InnerShadow { color: BLACK, opacity: x, angle_deg: x, distance: x, size: x, spread: x },
                LayerEffect::InnerGlow { color: BLACK, opacity: x, size: x },
                LayerEffect::Stroke { color: BLACK, width: x, position: StrokePosition::Centre },
                LayerEffect::ColorOverlay { color: BLACK, opacity: x },
            ]
            .into_iter()
            .map(|effect| EffectEntry { effect, enabled: true })
            .collect();
            let _ = render(&img, &fx);
            let _ = reach(&fx);
            let _ = render(&RgbaImage::new(1, 1), &fx);
        }
    }

    #[test]
    fn serde_round_trip() {
        let fx: Vec<EffectEntry> = LayerEffect::all_defaults().into_iter().map(|effect| EffectEntry { effect, enabled: true }).collect();
        let s = serde_json::to_string(&fx).unwrap();
        let back: Vec<EffectEntry> = serde_json::from_str(&s).unwrap();
        assert_eq!(back, fx);
    }

    /// `cargo test --release -p brightwork-core -- --ignored --nocapture effects_timing`
    #[test]
    #[ignore]
    fn effects_timing() {
        let (w, h) = (6000u32, 4000u32);
        let img = RgbaImage::from_fn(w, h, |x, y| {
            let inside = (x as i64 - 3000).pow(2) * 4 + (y as i64 - 2000).pow(2) * 9 < 25_000_000;
            if inside { Rgba([200, 120, 40, 255]) } else { Rgba([0; 4]) }
        });
        assert_eq!(img.get_pixel(3000, 2000).0[3], 255);
        assert_eq!(img.get_pixel(100, 100).0[3], 0);
        let fx = one(LayerEffect::DropShadow { color: BLACK, opacity: 0.75, angle_deg: 120.0, distance: 20.0, size: 30.0, spread: 10.0 });
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let out = render(&img, &fx);
            eprintln!("drop shadow on {w}x{h}: {:?}", t.elapsed());
            assert_eq!(out.dimensions(), (w, h));
            // Shadow falls down-right of the ellipse's bottom edge (y ≈ 2833).
            assert!(out.get_pixel(3010, 2845).0[3] > 100, "{:?}", out.get_pixel(3010, 2845));
        }
        let fx = one(LayerEffect::DropShadow { color: BLACK, opacity: 0.75, angle_deg: 120.0, distance: 20.0, size: 30.0, spread: 0.0 });
        let t = std::time::Instant::now();
        let _ = render(&img, &fx);
        eprintln!("drop shadow, no spread: {:?}", t.elapsed());
    }
}
