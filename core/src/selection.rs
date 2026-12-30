//! Selections are canvas-size grey masks: 255 fully selected, 0 not, in between partly (soft edges).

use crate::document::Rect;
use image::{GrayImage, Luma, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Combine {
    #[default]
    Replace,
    Add,
    Subtract,
    Intersect,
}

impl Combine {
    pub const ALL: [Combine; 4] = [Combine::Replace, Combine::Add, Combine::Subtract, Combine::Intersect];
    pub fn name(self) -> &'static str {
        match self {
            Combine::Replace => "New",
            Combine::Add => "Add",
            Combine::Subtract => "Subtract",
            Combine::Intersect => "Intersect",
        }
    }
}

/// Merge a new shape into an existing selection. Returns `None` when nothing at all is left selected.
pub fn combine(existing: Option<&GrayImage>, shape: GrayImage, how: Combine) -> Option<GrayImage> {
    let out = match (how, existing) {
        (Combine::Replace, _) | (Combine::Add, None) => shape,
        (Combine::Subtract, None) | (Combine::Intersect, None) => return None,
        (_, Some(old)) => {
            let mut out = old.clone();
            for (o, s) in out.as_mut().iter_mut().zip(shape.as_raw()) {
                *o = match how {
                    Combine::Add => (*o).max(*s),
                    Combine::Subtract => ((*o as u32 * (255 - *s as u32)) / 255) as u8,
                    Combine::Intersect => (*o).min(*s),
                    Combine::Replace => unreachable!(),
                };
            }
            out
        }
    };
    if out.as_raw().iter().all(|&v| v == 0) { None } else { Some(out) }
}

pub fn all(w: u32, h: u32) -> GrayImage {
    GrayImage::from_pixel(w, h, Luma([255]))
}

pub fn rect(w: u32, h: u32, r: Rect) -> GrayImage {
    let mut m = GrayImage::new(w, h);
    let r = r.intersect(&Rect::new(0, 0, w, h));
    for y in r.y..r.bottom() {
        let row = (y * w) as usize;
        m.as_mut()[row + r.x as usize..row + r.right() as usize].fill(255);
    }
    m
}

/// An ellipse inside the box (x0,y0)-(x1,y1), with anti-aliased edges (4×4 samples per edge pixel).
pub fn ellipse(w: u32, h: u32, x0: f32, y0: f32, x1: f32, y1: f32) -> GrayImage {
    let mut m = GrayImage::new(w, h);
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (rx, ry) = (((x1 - x0) / 2.0).abs(), ((y1 - y0) / 2.0).abs());
    if rx < 0.5 || ry < 0.5 {
        return m;
    }
    let b = Rect::from_f32_clipped(cx - rx, cy - ry, cx + rx, cy + ry, w, h);
    let inside = |x: f32, y: f32| {
        let dx = (x - cx) / rx;
        let dy = (y - cy) / ry;
        dx * dx + dy * dy <= 1.0
    };
    let width = w as usize;
    m.as_mut().par_chunks_mut(width).enumerate().skip(b.y as usize).take(b.h as usize).for_each(|(y, row)| {
        for x in b.x as usize..b.right() as usize {
            let (fx, fy) = (x as f32, y as f32);
            let corners = [inside(fx, fy), inside(fx + 1.0, fy), inside(fx, fy + 1.0), inside(fx + 1.0, fy + 1.0)];
            row[x] = if corners.iter().all(|&c| c) {
                255
            } else if corners.iter().all(|&c| !c) && !inside(fx + 0.5, fy + 0.5) {
                0
            } else {
                let mut n = 0;
                for sy in 0..4 {
                    for sx in 0..4 {
                        n += inside(fx + (sx as f32 + 0.5) / 4.0, fy + (sy as f32 + 0.5) / 4.0) as u32;
                    }
                }
                (n * 255 / 16) as u8
            };
        }
    });
    m
}

/// A polygon (lasso), even-odd rule, 4 vertical samples per pixel for smooth-ish edges.
pub fn polygon(w: u32, h: u32, points: &[(f32, f32)]) -> GrayImage {
    let mut m = GrayImage::new(w, h);
    if points.len() < 3 {
        return m;
    }
    let width = w as usize;
    let edges: Vec<((f32, f32), (f32, f32))> =
        (0..points.len()).map(|i| (points[i], points[(i + 1) % points.len()])).collect();
    m.as_mut().par_chunks_mut(width).enumerate().for_each(|(y, row)| {
        let mut cover = vec![0u16; width];
        for s in 0..4 {
            let sy = y as f32 + (s as f32 + 0.5) / 4.0;
            let mut xs: Vec<f32> = edges
                .iter()
                .filter(|((_, ay), (_, by))| (*ay <= sy) != (*by <= sy))
                .map(|((ax, ay), (bx, by))| ax + (sy - ay) / (by - ay) * (bx - ax))
                .collect();
            xs.sort_by(f32::total_cmp);
            for pair in xs.chunks(2) {
                if pair.len() < 2 {
                    break;
                }
                let start = (pair[0] - 0.5).ceil().max(0.0) as usize;
                let end = ((pair[1] - 0.5).floor() as i64 + 1).clamp(0, width as i64) as usize;
                for c in cover.iter_mut().take(end).skip(start) {
                    *c += 1;
                }
            }
        }
        for (r, c) in row.iter_mut().zip(cover) {
            *r = (c.min(4) as u32 * 255 / 4) as u8;
        }
    });
    m
}

/// Magic wand: pixels whose colour is within `tolerance` (0..255, max channel difference incl. alpha)
/// of the clicked pixel; only the connected region unless `contiguous` is false.
pub fn magic_wand(img: &RgbaImage, x: u32, y: u32, tolerance: u8, contiguous: bool) -> GrayImage {
    let (w, h) = img.dimensions();
    let mut m = GrayImage::new(w, h);
    if x >= w || y >= h {
        return m;
    }
    let seed = img.get_pixel(x, y).0;
    let close = |p: &[u8]| (0..4).all(|c| (p[c] as i32 - seed[c] as i32).unsigned_abs() <= tolerance as u32);
    let raw = img.as_raw();
    if !contiguous {
        m.as_mut().par_iter_mut().zip(raw.par_chunks(4)).for_each(|(o, p)| *o = if close(p) { 255 } else { 0 });
        return m;
    }
    let mut queue = VecDeque::from([(x, y)]);
    m.put_pixel(x, y, Luma([255]));
    while let Some((cx, cy)) = queue.pop_front() {
        let mut visit = |nx: u32, ny: u32| {
            let i = (ny * w + nx) as usize;
            if m.as_raw()[i] == 0 && close(&raw[i * 4..i * 4 + 4]) {
                m.as_mut()[i] = 255;
                queue.push_back((nx, ny));
            }
        };
        if cx > 0 {
            visit(cx - 1, cy);
        }
        if cx + 1 < w {
            visit(cx + 1, cy);
        }
        if cy > 0 {
            visit(cx, cy - 1);
        }
        if cy + 1 < h {
            visit(cx, cy + 1);
        }
    }
    m
}

pub fn invert(m: &GrayImage) -> GrayImage {
    let mut out = m.clone();
    out.as_mut().par_iter_mut().for_each(|v| *v = 255 - *v);
    out
}

/// Soften the selection edge by `radius` pixels (three box blurs ≈ Gaussian).
pub fn feather(m: &GrayImage, radius: f32) -> GrayImage {
    let mut out = m.clone();
    let r = (radius / 1.7).round().max(0.0) as usize;
    if r == 0 {
        return out;
    }
    for _ in 0..3 {
        box_blur_gray(&mut out, r);
    }
    out
}

/// Grow (positive) or shrink (negative) the selection by whole pixels.
pub fn grow(m: &GrayImage, by: i32) -> GrayImage {
    let (w, h) = m.dimensions();
    let r = by.unsigned_abs() as i64;
    let take_max = by > 0;
    let pick = |a: u8, b: u8| if take_max { a.max(b) } else { a.min(b) };
    // separable square structuring element: rows then columns
    let mut tmp = m.clone();
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            let mut v = m.as_raw()[(y * w as i64 + x) as usize];
            for dx in -r..=r {
                let sx = x + dx;
                let s = if (0..w as i64).contains(&sx) { m.as_raw()[(y * w as i64 + sx) as usize] } else if take_max { 0 } else { 0 };
                v = pick(v, s);
            }
            tmp.as_mut()[(y * w as i64 + x) as usize] = v;
        }
    }
    let mut out = tmp.clone();
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            let mut v = tmp.as_raw()[(y * w as i64 + x) as usize];
            for dy in -r..=r {
                let sy = y + dy;
                let s = if (0..h as i64).contains(&sy) { tmp.as_raw()[(sy * w as i64 + x) as usize] } else { 0 };
                v = pick(v, s);
            }
            out.as_mut()[(y * w as i64 + x) as usize] = v;
        }
    }
    out
}

fn box_blur_gray(m: &mut GrayImage, r: usize) {
    let (w, h) = (m.width() as usize, m.height() as usize);
    let pass = |data: &mut [u8], len: usize, stride: usize, count: usize, step: usize| {
        let mut line = vec![0u8; len];
        for k in 0..count {
            let base = k * step;
            for (i, v) in line.iter_mut().enumerate() {
                *v = data[base + i * stride];
            }
            let mut sum: u32 = 0;
            let at = |i: i64| line[i.clamp(0, len as i64 - 1) as usize] as u32;
            for i in -(r as i64)..=(r as i64) {
                sum += at(i);
            }
            let n = (2 * r + 1) as u32;
            for i in 0..len {
                data[base + i * stride] = ((sum + n / 2) / n) as u8;
                sum += at(i as i64 + r as i64 + 1);
                sum -= at(i as i64 - r as i64);
            }
        }
    };
    if w == 0 || h == 0 {
        return;
    }
    let data = m.as_mut();
    pass(data, w, 1, h, w);
    pass(data, h, w, w, 1);
}

/// Bounding box of everything at least partly selected.
pub fn bounds(m: &GrayImage) -> Option<Rect> {
    let (w, h) = m.dimensions();
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for y in 0..h {
        let row = &m.as_raw()[(y * w) as usize..((y + 1) * w) as usize];
        if let Some(first) = row.iter().position(|&v| v > 0) {
            let last = row.iter().rposition(|&v| v > 0).unwrap();
            x0 = x0.min(first as u32);
            x1 = x1.max(last as u32 + 1);
            y0 = y0.min(y);
            y1 = y + 1;
        }
    }
    if x0 == u32::MAX { None } else { Some(Rect::new(x0, y0, x1 - x0, y1 - y0)) }
}

/// The selection's outline as line segments in canvas coordinates (for "marching ants").
/// Neighbouring unit edges are joined into runs, so a rectangle gives four segments.
pub fn outline(m: &GrayImage) -> Vec<[(u32, u32); 2]> {
    let (w, h) = m.dimensions();
    let on = |x: i64, y: i64| x >= 0 && y >= 0 && x < w as i64 && y < h as i64 && m.as_raw()[(y as u32 * w + x as u32) as usize] >= 128;
    let mut segs = vec![];
    // horizontal edges between row y-1 and y
    for y in 0..=h as i64 {
        let mut start: Option<i64> = None;
        for x in 0..=w as i64 {
            let edge = x < w as i64 && on(x, y - 1) != on(x, y);
            match (edge, start) {
                (true, None) => start = Some(x),
                (false, Some(s)) => {
                    segs.push([(s as u32, y as u32), (x as u32, y as u32)]);
                    start = None;
                }
                _ => {}
            }
        }
    }
    for x in 0..=w as i64 {
        let mut start: Option<i64> = None;
        for y in 0..=h as i64 {
            let edge = y < h as i64 && on(x - 1, y) != on(x, y);
            match (edge, start) {
                (true, None) => start = Some(y),
                (false, Some(s)) => {
                    segs.push([(x as u32, s as u32), (x as u32, y as u32)]);
                    start = None;
                }
                _ => {}
            }
        }
    }
    segs
}

/// Select by colour across the whole image: how close each pixel is to `color` (0..255 per channel),
/// soft-edged. `fuzziness` 0..200: how far a colour may differ and still be partly selected.
pub fn color_range(img: &RgbaImage, color: [u8; 3], fuzziness: f32) -> GrayImage {
    let (w, h) = img.dimensions();
    let fuzz = fuzziness.max(1.0);
    let lab = |p: [u8; 3]| {
        // perceptual-ish distance: weighted RGB ("redmean")
        (p[0] as f32, p[1] as f32, p[2] as f32)
    };
    let t = lab(color);
    let data: Vec<u8> = img
        .as_raw()
        .par_chunks(4)
        .map(|p| {
            if p[3] == 0 {
                return 0;
            }
            let c = lab([p[0], p[1], p[2]]);
            let rmean = (c.0 + t.0) / 2.0;
            let (dr, dg, db) = (c.0 - t.0, c.1 - t.1, c.2 - t.2);
            let d = (((512.0 + rmean) * dr * dr) / 256.0 + 4.0 * dg * dg + ((767.0 - rmean) * db * db) / 256.0).sqrt() / 3.0;
            let v = 1.0 - (d / fuzz);
            (v.clamp(0.0, 1.0) * 255.0).round() as u8
        })
        .collect();
    GrayImage::from_raw(w, h, data).unwrap()
}

#[cfg(test)]
mod tests {

    #[test]
    fn color_range_picks_similar_colours_softly() {
        let mut img = RgbaImage::new(3, 1);
        img.put_pixel(0, 0, image::Rgba([250, 10, 10, 255]));
        img.put_pixel(1, 0, image::Rgba([200, 40, 40, 255]));
        img.put_pixel(2, 0, image::Rgba([10, 10, 250, 255]));
        let m = color_range(&img, [255, 0, 0], 60.0);
        let v: Vec<u8> = m.as_raw().clone();
        assert!(v[0] > 200 && v[1] > 0 && v[1] < v[0] && v[2] == 0, "{v:?}");
    }

    use super::*;

    #[test]
    fn rect_and_bounds_and_outline() {
        let m = rect(10, 10, Rect::new(2, 3, 4, 5));
        assert_eq!(bounds(&m), Some(Rect::new(2, 3, 4, 5)));
        assert_eq!(outline(&m).len(), 4);
        assert_eq!(bounds(&GrayImage::new(5, 5)), None);
    }

    #[test]
    fn combine_modes() {
        let a = rect(10, 1, Rect::new(0, 0, 6, 1));
        let b = rect(10, 1, Rect::new(4, 0, 6, 1));
        let add = combine(Some(&a), b.clone(), Combine::Add).unwrap();
        assert_eq!(bounds(&add), Some(Rect::new(0, 0, 10, 1)));
        let sub = combine(Some(&a), b.clone(), Combine::Subtract).unwrap();
        assert_eq!(bounds(&sub), Some(Rect::new(0, 0, 4, 1)));
        let int = combine(Some(&a), b.clone(), Combine::Intersect).unwrap();
        assert_eq!(bounds(&int), Some(Rect::new(4, 0, 2, 1)));
        assert!(combine(Some(&a), rect(10, 1, Rect::new(8, 0, 2, 1)), Combine::Intersect).is_none());
        assert!(combine(None, b, Combine::Subtract).is_none());
    }

    #[test]
    fn ellipse_and_polygon_areas_are_about_right() {
        let e = ellipse(200, 200, 0.0, 0.0, 200.0, 200.0);
        let area: f32 = e.as_raw().iter().map(|&v| v as f32 / 255.0).sum();
        assert!((area - std::f32::consts::PI * 10000.0).abs() < 100.0, "{area}");
        let p = polygon(100, 100, &[(10.0, 10.0), (90.0, 10.0), (90.0, 90.0), (10.0, 90.0)]);
        let area: f32 = p.as_raw().iter().map(|&v| v as f32 / 255.0).sum();
        assert!((area - 6400.0).abs() < 1.0, "{area}");
        let tri = polygon(100, 100, &[(0.0, 0.0), (100.0, 0.0), (0.0, 100.0)]);
        let area: f32 = tri.as_raw().iter().map(|&v| v as f32 / 255.0).sum();
        assert!((area - 5000.0).abs() < 60.0, "{area}");
    }

    #[test]
    fn magic_wand_stops_at_other_colours() {
        let mut img = RgbaImage::from_pixel(10, 1, image::Rgba([0, 0, 0, 255]));
        img.put_pixel(5, 0, image::Rgba([255, 255, 255, 255]));
        let m = magic_wand(&img, 0, 0, 10, true);
        assert_eq!(bounds(&m), Some(Rect::new(0, 0, 5, 1)));
        let all_black = magic_wand(&img, 0, 0, 10, false);
        assert_eq!(all_black.as_raw().iter().filter(|&&v| v == 255).count(), 9);
        assert_eq!(bounds(&magic_wand(&img, 99, 0, 10, true)), None);
    }

    #[test]
    fn feather_softens_and_grow_grows() {
        let m = rect(40, 40, Rect::new(10, 10, 20, 20));
        let f = feather(&m, 4.0);
        let edge = f.get_pixel(10, 20).0[0];
        assert!(edge > 60 && edge < 200, "{edge}");
        assert_eq!(f.get_pixel(20, 20).0[0], 255);
        assert_eq!(bounds(&grow(&m, 2)), Some(Rect::new(8, 8, 24, 24)));
        assert_eq!(bounds(&grow(&m, -2)), Some(Rect::new(12, 12, 16, 16)));
    }
}
