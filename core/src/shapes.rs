//! Vector shapes rasterised with anti-aliasing, and "stroke selection".
//!
//! Every shape is reduced to one closed polygon (curves are flattened to well under 0.1 px of
//! error). Coverage comes from the exact signed distance to that polygon, evaluated per pixel
//! centre (`coverage = clamp(0.5 - d)`), so edges are anti-aliased at any angle. Strokes are
//! centred on the outline: the outer edge is the polygon offset outward with miter joins
//! (bevelled beyond a miter limit of 4), the inner edge is the true inward offset, so corners of
//! rectangles, polygons and stars stay sharp. Only the shape's padded bounding box is visited,
//! rows run in parallel, and all writes are src-over in straight alpha.

use crate::blend::{composite_pixel, BlendMode};
use crate::document::Rect;
use image::{GrayImage, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

type Pt = (f32, f32);

const MITER_LIMIT: f32 = 4.0;
/// Biggest stroke width accepted, in pixels.
const MAX_WIDTH: f32 = 10_000.0;

/// What to draw. For `Line` and `Arrow` the two points are the ends; for the rest they are
/// opposite corners of the bounding box (in any order), and `Polygon`/`Star` are inscribed in
/// the ellipse that fills that box.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum ShapeKind {
    #[default]
    Rectangle,
    /// Corner radius in pixels (clamped to half the shorter side).
    RoundedRectangle { radius: f32 },
    Ellipse,
    Line,
    /// `head` is the arrow head's length in pixels; it is `head` + the line width wide.
    Arrow { head: f32 },
    /// Regular polygon with `sides` (3..=1000), first vertex at the top.
    Polygon { sides: u32 },
    /// Star with `points` (3..=1000) tips; `inner` (0.01..1) is the inner radius as a fraction
    /// of the outer one.
    Star { points: u32, inner: f32 },
}

/// How a shape is painted. `stroke` is (colour, width in px). `Line` and `Arrow` are painted
/// with the stroke; with no stroke they use the fill colour at 1 px.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShapeStyle {
    pub fill: Option<[u8; 4]>,
    pub stroke: Option<([u8; 4], f32)>,
}

impl Default for ShapeStyle {
    fn default() -> Self {
        ShapeStyle { fill: Some([0, 0, 0, 255]), stroke: None }
    }
}

/// Where a stroke sits relative to an edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum StrokePosition {
    Inside,
    #[default]
    Centre,
    Outside,
}

// ---------------------------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------------------------

fn finite(p: Pt) -> bool {
    p.0.is_finite() && p.1.is_finite()
}

/// Rotates points by `angle_deg` (clockwise on screen) about `c`.
pub(crate) fn rotator(c: Pt, angle_deg: f32) -> impl Fn(Pt) -> Pt {
    let a = if angle_deg.is_finite() { angle_deg.to_radians() } else { 0.0 };
    let (s, co) = a.sin_cos();
    move |p: Pt| {
        let (x, y) = (p.0 - c.0, p.1 - c.1);
        (c.0 + x * co - y * s, c.1 + x * s + y * co)
    }
}

/// Segments needed for an arc of `sweep` radians and radius `r` to stay within ~0.05 px.
pub(crate) fn arc_segments(r: f32, sweep: f32) -> usize {
    let step = 2.0 * (0.1 / r.max(0.1)).sqrt();
    ((sweep / step).ceil() as usize).clamp(2, 4096)
}

/// The closed outline of a box-based shape, before rotation. `None` for Line/Arrow.
pub(crate) fn closed_polygon_local(kind: &ShapeKind, p0: Pt, p1: Pt) -> Option<Vec<Pt>> {
    let (x0, x1) = (p0.0.min(p1.0), p0.0.max(p1.0));
    let (y0, y1) = (p0.1.min(p1.1), p0.1.max(p1.1));
    let (cx, cy, rx, ry) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0) / 2.0, (y1 - y0) / 2.0);
    use std::f32::consts::{FRAC_PI_2, PI, TAU};
    let pts = match kind {
        ShapeKind::Line | ShapeKind::Arrow { .. } => return None,
        ShapeKind::Rectangle => vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
        ShapeKind::RoundedRectangle { radius } => {
            let r = if radius.is_finite() { radius.clamp(0.0, rx.min(ry)) } else { 0.0 };
            if r < 0.01 {
                vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
            } else {
                let n = arc_segments(r, FRAC_PI_2);
                let mut v = Vec::with_capacity(4 * (n + 1));
                // Corner centres clockwise from top-right, each arc starting where the last ended.
                let corners = [(x1 - r, y0 + r, -FRAC_PI_2), (x1 - r, y1 - r, 0.0), (x0 + r, y1 - r, FRAC_PI_2), (x0 + r, y0 + r, PI)];
                for (ccx, ccy, a0) in corners {
                    for i in 0..=n {
                        let a = a0 + FRAC_PI_2 * i as f32 / n as f32;
                        v.push((ccx + r * a.cos(), ccy + r * a.sin()));
                    }
                }
                v
            }
        }
        ShapeKind::Ellipse => {
            let n = arc_segments(rx.max(ry), TAU).max(8);
            (0..n).map(|i| {
                let a = TAU * i as f32 / n as f32;
                (cx + rx * a.cos(), cy + ry * a.sin())
            })
            .collect()
        }
        ShapeKind::Polygon { sides } => {
            let n = (*sides).clamp(3, 1000) as usize;
            (0..n).map(|i| {
                let a = -FRAC_PI_2 + TAU * i as f32 / n as f32;
                (cx + rx * a.cos(), cy + ry * a.sin())
            })
            .collect()
        }
        ShapeKind::Star { points, inner } => {
            let n = (*points).clamp(3, 1000) as usize;
            let k = if inner.is_finite() { inner.clamp(0.01, 1.0) } else { 0.5 };
            (0..2 * n)
                .map(|i| {
                    let a = -FRAC_PI_2 + PI * i as f32 / n as f32;
                    let s = if i % 2 == 0 { 1.0 } else { k };
                    (cx + rx * s * a.cos(), cy + ry * s * a.sin())
                })
                .collect()
        }
    };
    Some(pts)
}

/// End points of a Line/Arrow after rotation about their midpoint.
pub(crate) fn line_ends(p0: Pt, p1: Pt, angle_deg: f32) -> (Pt, Pt) {
    let rot = rotator(((p0.0 + p1.0) / 2.0, (p0.1 + p1.1) / 2.0), angle_deg);
    (rot(p0), rot(p1))
}

/// Arrow head geometry: (unit direction, unit normal, head base point, head length).
fn arrow_head(a: Pt, b: Pt, head: f32) -> Option<(Pt, Pt, Pt, f32)> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-6 {
        return None;
    }
    let d = (dx / len, dy / len);
    let l = if head.is_finite() { head.clamp(0.0, len) } else { 0.0 };
    Some((d, (-d.1, d.0), (b.0 - d.0 * l, b.1 - d.1 * l), l))
}

/// The filled outline of a Line/Arrow `width` px wide (butt ends).
pub(crate) fn line_polygon(kind: &ShapeKind, a: Pt, b: Pt, width: f32) -> Vec<Pt> {
    let head = match kind {
        ShapeKind::Arrow { head } => *head,
        _ => 0.0,
    };
    let Some((d, n, m, l)) = arrow_head(a, b, head) else { return Vec::new() };
    let h = width / 2.0;
    let off = |p: Pt, s: f32| (p.0 + n.0 * s, p.1 + n.1 * s);
    if l <= 0.0 {
        return vec![off(a, h), off(b, h), off(b, -h), off(a, -h)];
    }
    let _ = d;
    let hw = h + l / 2.0;
    vec![off(a, h), off(m, h), off(m, hw), b, off(m, -hw), off(m, -h), off(a, -h)]
}

fn signed_area(p: &[Pt]) -> f32 {
    let n = p.len();
    (0..n).map(|i| {
        let (a, b) = (p[i], p[(i + 1) % n]);
        a.0 * b.1 - b.0 * a.1
    })
    .sum::<f32>()
        / 2.0
}

/// Drop consecutive duplicate points (including last == first).
fn dedup(p: &[Pt]) -> Vec<Pt> {
    let mut v: Vec<Pt> = Vec::with_capacity(p.len());
    for &q in p {
        if v.last().is_none_or(|l: &Pt| (l.0 - q.0).abs() > 1e-4 || (l.1 - q.1).abs() > 1e-4) {
            v.push(q);
        }
    }
    while v.len() > 1 {
        let (f, l) = (v[0], v[v.len() - 1]);
        if (f.0 - l.0).abs() <= 1e-4 && (f.1 - l.1).abs() <= 1e-4 {
            v.pop();
        } else {
            break;
        }
    }
    v
}

/// The polygon offset outward by `h` with miter joins (bevel beyond the miter limit).
fn miter_offset(p: &[Pt], h: f32) -> Vec<Pt> {
    let n = p.len();
    let s = signed_area(p).signum();
    let unit = |a: Pt, b: Pt| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let l = (dx * dx + dy * dy).sqrt().max(1e-12);
        (dx / l, dy / l)
    };
    let mut out = Vec::with_capacity(n + 8);
    for i in 0..n {
        let (prev, cur, next) = (p[(i + n - 1) % n], p[i], p[(i + 1) % n]);
        let (d0, d1) = (unit(prev, cur), unit(cur, next));
        let n0 = (s * d0.1, -s * d0.0);
        let n1 = (s * d1.1, -s * d1.0);
        let k = 1.0 + n0.0 * n1.0 + n0.1 * n1.1;
        let convex = (d0.0 * d1.1 - d0.1 * d1.0) * s >= 0.0;
        let bevel = if convex { k < 2.0 / (MITER_LIMIT * MITER_LIMIT) } else { k < 1e-4 };
        if bevel {
            out.push((cur.0 + h * n0.0, cur.1 + h * n0.1));
            out.push((cur.0 + h * n1.0, cur.1 + h * n1.1));
        } else {
            out.push((cur.0 + h * (n0.0 + n1.0) / k, cur.1 + h * (n0.1 + n1.1) / k));
        }
    }
    out
}

fn bbox(p: &[Pt]) -> (f32, f32, f32, f32) {
    p.iter().fold((f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY), |b, q| {
        (b.0.min(q.0), b.1.min(q.1), b.2.max(q.0), b.3.max(q.1))
    })
}

// ---------------------------------------------------------------------------------------------
// Rasterising
// ---------------------------------------------------------------------------------------------

/// Signed distance (negative inside, non-zero winding) from the centres of the pixels
/// `x0 .. x0 + out.len()` on the row with centre `yc` to the polygon. Distances beyond `margin`
/// are reported as ±infinity.
fn row_sd(poly: &[Pt], yc: f32, x0: usize, out: &mut [f32], margin: f32, cross: &mut Vec<(f32, i32)>) {
    out.fill(f32::INFINITY);
    cross.clear();
    let n = poly.len();
    let len = out.len() as f32;
    for i in 0..n {
        let (a, b) = (poly[i], poly[(i + 1) % n]);
        if (a.1 <= yc) != (b.1 <= yc) {
            let t = (yc - a.1) / (b.1 - a.1);
            cross.push((a.0 + t * (b.0 - a.0), if b.1 > a.1 { 1 } else { -1 }));
        }
        if a.1.min(b.1) - margin > yc || a.1.max(b.1) + margin < yc {
            continue;
        }
        // The part of the segment inside the band yc ± margin bounds the pixels it can reach.
        let (ex, ey) = (b.0 - a.0, b.1 - a.1);
        let (mut t0, mut t1) = (0.0f32, 1.0f32);
        if ey.abs() > 1e-9 {
            let ta = (yc - margin - a.1) / ey;
            let tb = (yc + margin - a.1) / ey;
            t0 = ta.min(tb).max(0.0);
            t1 = ta.max(tb).min(1.0);
            if t0 > t1 {
                continue;
            }
        }
        let (xa, xb) = (a.0 + t0 * ex, a.0 + t1 * ex);
        let lo = (xa.min(xb) - margin - x0 as f32 - 0.5).floor().max(0.0);
        let hi = (xa.max(xb) + margin - x0 as f32 + 0.5).ceil().min(len);
        if lo >= hi {
            continue;
        }
        let len2 = ex * ex + ey * ey;
        let wy = yc - a.1;
        for (k, o) in out.iter_mut().enumerate().take(hi as usize).skip(lo as usize) {
            let wx = x0 as f32 + k as f32 + 0.5 - a.0;
            let t = if len2 > 0.0 { ((wx * ex + wy * ey) / len2).clamp(0.0, 1.0) } else { 0.0 };
            let (dx, dy) = (wx - t * ex, wy - t * ey);
            let d2 = dx * dx + dy * dy;
            if d2 < *o {
                *o = d2;
            }
        }
    }
    cross.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut ci, mut wind) = (0, 0);
    let m2 = margin * margin;
    for (k, o) in out.iter_mut().enumerate() {
        let px = x0 as f32 + k as f32 + 0.5;
        while ci < cross.len() && cross[ci].0 <= px {
            wind += cross[ci].1;
            ci += 1;
        }
        let d = if *o > m2 { f32::INFINITY } else { o.sqrt() };
        *o = if wind != 0 { -d } else { d };
    }
}

#[inline]
fn cov(sd: f32) -> f32 {
    (0.5 - sd).clamp(0.0, 1.0)
}

/// Fill and/or centre-stroke one closed polygon onto `img`. Returns the visited rect.
fn paint_polygon(img: &mut RgbaImage, poly: &[Pt], fill: Option<[u8; 4]>, stroke: Option<([u8; 4], f32)>) -> Rect {
    let poly = dedup(poly);
    let (w, h) = img.dimensions();
    if poly.len() < 3 || w == 0 || h == 0 || signed_area(&poly).abs() < 1e-4 || !poly.iter().all(|&p| finite(p)) {
        return Rect::default();
    }
    let fill = fill.filter(|c| c[3] > 0);
    let stroke = stroke.filter(|(c, sw)| c[3] > 0 && sw.is_finite() && *sw > 0.0).map(|(c, sw)| (c, sw.min(MAX_WIDTH)));
    if fill.is_none() && stroke.is_none() {
        return Rect::default();
    }
    let half = stroke.map_or(0.0, |s| s.1 / 2.0);
    let outer = stroke.map(|_| miter_offset(&poly, half));
    let (bx0, by0, bx1, by1) = bbox(outer.as_deref().unwrap_or(&poly));
    let rect = Rect::from_f32_clipped(bx0 - 1.0, by0 - 1.0, bx1 + 1.0, by1 + 1.0, w, h);
    if rect.is_empty() {
        return rect;
    }
    let main_margin = half + 1.5;
    let stride = w as usize * 4;
    let rows = &mut (**img)[rect.y as usize * stride..rect.bottom() as usize * stride];
    rows.par_chunks_mut(stride).enumerate().for_each_init(
        || (vec![0f32; rect.w as usize], vec![0f32; rect.w as usize], Vec::new()),
        |(sd, sdo, cross), (i, row)| {
            let yc = (rect.y as usize + i) as f32 + 0.5;
            row_sd(&poly, yc, rect.x as usize, sd, main_margin, cross);
            if let Some(o) = &outer {
                row_sd(o, yc, rect.x as usize, sdo, 1.5, cross);
            }
            for k in 0..rect.w as usize {
                let px = &mut row[(rect.x as usize + k) * 4..(rect.x as usize + k) * 4 + 4];
                let mut p = [px[0], px[1], px[2], px[3]];
                if let Some(c) = fill {
                    let f = cov(sd[k]);
                    if f > 0.0 {
                        p = composite_pixel(p, c, f, BlendMode::Normal);
                    }
                }
                if let Some((c, _)) = stroke {
                    let s = (cov(sdo[k]) - cov(sd[k] + half)).max(0.0);
                    if s > 0.0 {
                        p = composite_pixel(p, c, s, BlendMode::Normal);
                    }
                }
                px.copy_from_slice(&p);
            }
        },
    );
    rect
}

/// Draw onto `img` (src-over, straight alpha) the shape spanning from `p0` to `p1` (for
/// Line/Arrow: the end points; otherwise the bounding box corners, any order). `angle_deg`
/// rotates it clockwise about the box centre. Returns the changed rect (empty if nothing drew).
pub fn draw(img: &mut RgbaImage, kind: &ShapeKind, p0: (f32, f32), p1: (f32, f32), angle_deg: f32, style: &ShapeStyle) -> Rect {
    if !finite(p0) || !finite(p1) {
        return Rect::default();
    }
    match kind {
        ShapeKind::Line | ShapeKind::Arrow { .. } => {
            let paint = match style.stroke {
                Some((c, sw)) if c[3] > 0 && sw.is_finite() && sw > 0.0 => Some((c, sw.min(MAX_WIDTH))),
                _ => style.fill.map(|c| (c, 1.0)),
            };
            let Some((c, sw)) = paint else { return Rect::default() };
            let (a, b) = line_ends(p0, p1, angle_deg);
            paint_polygon(img, &line_polygon(kind, a, b, sw), Some(c), None)
        }
        _ => {
            let rot = rotator(((p0.0 + p1.0) / 2.0, (p0.1 + p1.1) / 2.0), angle_deg);
            let poly: Vec<Pt> = closed_polygon_local(kind, p0, p1).unwrap_or_default().into_iter().map(rot).collect();
            paint_polygon(img, &poly, style.fill, style.stroke)
        }
    }
}

/// The outline as a polyline in image coordinates, for a live on-screen preview. Closed shapes
/// repeat their first point at the end; a Line is its two ends; an Arrow is its shaft followed
/// by the two sides of its head.
pub fn outline(kind: &ShapeKind, p0: (f32, f32), p1: (f32, f32), angle_deg: f32) -> Vec<(f32, f32)> {
    if !finite(p0) || !finite(p1) {
        return Vec::new();
    }
    match kind {
        ShapeKind::Line => {
            let (a, b) = line_ends(p0, p1, angle_deg);
            vec![a, b]
        }
        ShapeKind::Arrow { head } => {
            let (a, b) = line_ends(p0, p1, angle_deg);
            match arrow_head(a, b, *head) {
                Some((_, n, m, l)) if l > 0.0 => {
                    let hw = l / 2.0;
                    vec![a, b, (m.0 + n.0 * hw, m.1 + n.1 * hw), b, (m.0 - n.0 * hw, m.1 - n.1 * hw)]
                }
                _ => vec![a, b],
            }
        }
        _ => {
            let rot = rotator(((p0.0 + p1.0) / 2.0, (p0.1 + p1.1) / 2.0), angle_deg);
            let mut v: Vec<Pt> = closed_polygon_local(kind, p0, p1).unwrap_or_default().into_iter().map(rot).collect();
            if let Some(&f) = v.first() {
                v.push(f);
            }
            v
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Distance transform and stroke selection
// ---------------------------------------------------------------------------------------------

const EDT_INF: f32 = 1e10;

/// 1-D squared distance transform of sampled function `f` (Felzenszwalb & Huttenlocher).
fn dt1d(f: &[f32], out: &mut [f32], v: &mut Vec<usize>, z: &mut Vec<f32>) {
    let n = f.len();
    if n == 0 {
        return;
    }
    v.clear();
    v.resize(n, 0);
    z.clear();
    z.resize(n + 1, 0.0);
    let mut k = 0usize;
    z[0] = f32::NEG_INFINITY;
    z[1] = f32::INFINITY;
    for q in 1..n {
        loop {
            let p = v[k];
            // Intersection of the parabolas at p and q, written so nothing exceeds f32's exact
            // integer range on wide images.
            let s = (((f[q] - f[p]) as f64 / (q - p) as f64 + (q + p) as f64) / 2.0) as f32;
            if s <= z[k] {
                // z[0] is -inf, so k never underflows.
                k -= 1;
            } else {
                k += 1;
                v[k] = q;
                z[k] = s;
                z[k + 1] = f32::INFINITY;
                break;
            }
        }
    }
    k = 0;
    for (q, o) in out.iter_mut().enumerate() {
        while z[k + 1] < q as f32 {
            k += 1;
        }
        let d = q as f32 - v[k] as f32;
        *o = d * d + f[v[k]];
    }
}

/// Euclidean distance from every cell of a `w`×`h` grid to the nearest cell where `seed` is
/// true (0 on seeds; about 1e5 if there are none). Row-major in and out.
pub(crate) fn edt(seed: &[bool], w: usize, h: usize) -> Vec<f32> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    // Columns first, on a transposed copy so each column is contiguous: two linear scans.
    let mut cols = vec![0f32; w * h];
    cols.par_chunks_mut(h).enumerate().for_each(|(x, col)| {
        let mut last: Option<usize> = None;
        for y in 0..h {
            if seed[y * w + x] {
                last = Some(y);
            }
            col[y] = last.map_or(EDT_INF, |l| (y - l) as f32);
        }
        let mut next: Option<usize> = None;
        for y in (0..h).rev() {
            if seed[y * w + x] {
                next = Some(y);
            }
            if let Some(nx) = next {
                col[y] = col[y].min((nx - y) as f32);
            }
            if col[y] < EDT_INF {
                col[y] *= col[y];
            }
        }
    });
    // Then rows, with the exact parabola envelope.
    let mut out = vec![0f32; w * h];
    out.par_chunks_mut(w).enumerate().for_each_init(
        || (vec![0f32; w], Vec::new(), Vec::new()),
        |(f, v, z), (y, row)| {
            for x in 0..w {
                f[x] = cols[x * h + y];
            }
            dt1d(f, row, v, z);
            for o in row.iter_mut() {
                *o = o.sqrt();
            }
        },
    );
    out
}

/// Bounding box of the cells at or above 128.
fn mask_bounds(m: &GrayImage) -> Option<Rect> {
    let w = m.width() as usize;
    if w == 0 || m.height() == 0 {
        return None;
    }
    let (x0, y0, x1, y1) = m
        .as_raw()
        .par_chunks(w)
        .enumerate()
        .filter_map(|(y, row)| {
            let first = row.iter().position(|&v| v >= 128)?;
            let last = row.iter().rposition(|&v| v >= 128)?;
            Some((first, y, last + 1, y + 1))
        })
        .reduce(|| (usize::MAX, usize::MAX, 0, 0), |a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)));
    (x1 > x0).then(|| Rect::new(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// Coverage (0..255, same size as `sel`) of a stroke `width` px wide along the 50% edge of
/// `sel`, and the rect outside which it is zero. Beyond the image counts as unselected.
pub(crate) fn stroke_coverage(sel: &GrayImage, width: f32, position: StrokePosition) -> (GrayImage, Rect) {
    let (iw, ih) = sel.dimensions();
    let mut out = GrayImage::new(iw, ih);
    let width = if width.is_finite() { width.clamp(0.0, MAX_WIDTH) } else { 0.0 };
    let Some(b) = mask_bounds(sel).filter(|_| width > 0.0) else { return (out, Rect::default()) };
    let grow = width.ceil() as u32 + 2;
    let win = Rect::from_f32_clipped(
        b.x as f32 - grow as f32,
        b.y as f32 - grow as f32,
        (b.right() + grow) as f32,
        (b.bottom() + grow) as f32,
        iw,
        ih,
    );
    // Grid = window plus one unselected cell all round (stands in for "beyond the image").
    let (gw, gh) = (win.w as usize + 2, win.h as usize + 2);
    let sraw = sel.as_raw();
    let inside: Vec<bool> = (0..gw * gh)
        .into_par_iter()
        .map(|i| {
            let (gx, gy) = (i % gw, i / gw);
            gx >= 1 && gy >= 1 && gx <= win.w as usize && gy <= win.h as usize && {
                let (x, y) = (win.x as usize + gx - 1, win.y as usize + gy - 1);
                sraw[y * iw as usize + x] >= 128
            }
        })
        .collect();
    let need_in = position != StrokePosition::Inside; // distance to the selection, for outside cells
    let need_out = position != StrokePosition::Outside; // distance to the outside, for inside cells
    let d_in = if need_in { edt(&inside, gw, gh) } else { Vec::new() };
    let d_out = if need_out {
        let outside: Vec<bool> = inside.par_iter().map(|&v| !v).collect();
        edt(&outside, gw, gh)
    } else {
        Vec::new()
    };
    let stride = iw as usize;
    let rows = &mut (*out)[win.y as usize * stride..win.bottom() as usize * stride];
    rows.par_chunks_mut(stride).enumerate().for_each(|(wy, row)| {
        for wx in 0..win.w as usize {
            let g = (wy + 1) * gw + wx + 1;
            let sd = if inside[g] {
                if need_out { -(d_out[g] - 0.5) } else { f32::NEG_INFINITY }
            } else if need_in {
                d_in[g] - 0.5
            } else {
                f32::INFINITY
            };
            let c = match position {
                StrokePosition::Inside => cov(sd).min(cov(-sd - width)),
                StrokePosition::Outside => cov(-sd).min(cov(sd - width)),
                StrokePosition::Centre => cov(sd.abs() - width / 2.0),
            };
            row[win.x as usize + wx] = (c * 255.0).round() as u8;
        }
    });
    (out, win)
}

/// Draw a stroke `width` px wide along the edge of a selection mask ("Stroke selection"),
/// inside, centred on or outside the 50% edge. Returns the changed rect.
pub fn stroke_selection(img: &mut RgbaImage, sel: &GrayImage, color: [u8; 4], width: f32, position: StrokePosition) -> Rect {
    if img.dimensions() != sel.dimensions() || color[3] == 0 {
        return Rect::default();
    }
    let (m, rect) = stroke_coverage(sel, width, position);
    if rect.is_empty() {
        return rect;
    }
    let stride = img.width() as usize;
    let mraw = m.as_raw();
    let rows = &mut (**img)[rect.y as usize * stride * 4..rect.bottom() as usize * stride * 4];
    rows.par_chunks_mut(stride * 4).enumerate().for_each(|(i, row)| {
        let y = rect.y as usize + i;
        for x in rect.x as usize..rect.right() as usize {
            let k = mraw[y * stride + x];
            if k > 0 {
                let px = &mut row[x * 4..x * 4 + 4];
                let p = composite_pixel([px[0], px[1], px[2], px[3]], color, k as f32 / 255.0, BlendMode::Normal);
                px.copy_from_slice(&p);
            }
        }
    });
    rect
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Luma, Rgba};

    const RED: [u8; 4] = [255, 0, 0, 255];

    fn fill_only(c: [u8; 4]) -> ShapeStyle {
        ShapeStyle { fill: Some(c), stroke: None }
    }
    fn stroke_only(c: [u8; 4], w: f32) -> ShapeStyle {
        ShapeStyle { fill: None, stroke: Some((c, w)) }
    }
    /// Total coverage in pixels (sum of alpha / 255).
    fn area(img: &RgbaImage) -> f32 {
        img.pixels().map(|p| p.0[3] as f32 / 255.0).sum()
    }
    fn a(img: &RgbaImage, x: u32, y: u32) -> u8 {
        img.get_pixel(x, y).0[3]
    }
    fn draw_on(w: u32, h: u32, kind: ShapeKind, p0: Pt, p1: Pt, ang: f32, style: &ShapeStyle) -> (RgbaImage, Rect) {
        let mut img = RgbaImage::new(w, h);
        let r = draw(&mut img, &kind, p0, p1, ang, style);
        (img, r)
    }

    #[test]
    fn pixel_aligned_rectangle_is_exact() {
        let (img, r) = draw_on(40, 30, ShapeKind::Rectangle, (30.0, 20.0), (10.0, 10.0), 0.0, &fill_only(RED));
        for (x, y, p) in img.enumerate_pixels() {
            let inside = (10..30).contains(&x) && (10..20).contains(&y);
            assert_eq!(p.0, if inside { RED } else { [0; 4] }, "{x},{y}");
        }
        assert!(r.x <= 10 && r.y <= 10 && r.right() >= 30 && r.bottom() >= 20);
    }

    #[test]
    fn fractional_shapes_cover_their_area() {
        let s = fill_only(RED);
        let (img, _) = draw_on(50, 40, ShapeKind::Rectangle, (10.3, 5.7), (40.6, 30.2), 0.0, &s);
        let want = 30.3 * 24.5;
        assert!((area(&img) - want).abs() < want * 0.005, "{} vs {want}", area(&img));

        let (img, _) = draw_on(120, 90, ShapeKind::Ellipse, (10.0, 10.0), (110.0, 70.0), 0.0, &s);
        let want = std::f32::consts::PI * 50.0 * 30.0;
        assert!((area(&img) - want).abs() < want * 0.005, "ellipse {} vs {want}", area(&img));

        let (img, _) = draw_on(120, 120, ShapeKind::Polygon { sides: 6 }, (10.0, 10.0), (110.0, 110.0), 0.0, &s);
        let want = 3.0 * 50f32 * 50.0 * (std::f32::consts::TAU / 6.0).sin();
        assert!((area(&img) - want).abs() < want * 0.01, "hexagon {} vs {want}", area(&img));

        // Star area: 2n triangles centre–tip–valley.
        let (n, r, k) = (5.0f32, 50.0f32, 0.4f32);
        let (img, _) = draw_on(120, 120, ShapeKind::Star { points: 5, inner: k }, (10.0, 10.0), (110.0, 110.0), 0.0, &s);
        let want = 2.0 * n * 0.5 * r * (r * k) * (std::f32::consts::PI / n).sin();
        assert!((area(&img) - want).abs() < want * 0.01, "star {} vs {want}", area(&img));
        // A star tip is at the top centre.
        assert!(a(&img, 60, 14) > 200 && a(&img, 60, 9) == 0);

        // Rounded rectangle: box minus the four corner squares plus four quarter circles.
        let (img, _) = draw_on(120, 90, ShapeKind::RoundedRectangle { radius: 15.0 }, (10.0, 10.0), (110.0, 80.0), 0.0, &s);
        let want = 100.0 * 70.0 - (4.0 - std::f32::consts::PI) * 225.0;
        assert!((area(&img) - want).abs() < want * 0.005, "rounded {} vs {want}", area(&img));
        assert_eq!(a(&img, 10, 10), 0, "corner cut off");
        assert_eq!(a(&img, 60, 10), 255);
    }

    #[test]
    fn edges_are_antialiased() {
        let (img, _) = draw_on(40, 40, ShapeKind::Rectangle, (10.5, 10.0), (30.0, 30.0), 0.0, &fill_only(RED));
        assert!(a(&img, 10, 20).abs_diff(128) <= 2, "half-covered column: {}", a(&img, 10, 20));
        let (img, _) = draw_on(60, 60, ShapeKind::Ellipse, (5.0, 5.0), (55.0, 55.0), 0.0, &fill_only(RED));
        let partial = img.pixels().filter(|p| p.0[3] > 0 && p.0[3] < 255).count();
        assert!(partial > 100, "ellipse edge should have many partial pixels, got {partial}");
    }

    #[test]
    fn rotation_turns_about_the_centre() {
        let s = fill_only(RED);
        let (rot, _) = draw_on(60, 60, ShapeKind::Rectangle, (20.0, 25.0), (40.0, 35.0), 90.0, &s);
        let (tall, _) = draw_on(60, 60, ShapeKind::Rectangle, (25.0, 20.0), (35.0, 40.0), 0.0, &s);
        let diff = rot.as_raw().iter().zip(tall.as_raw()).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        assert!(diff <= 2, "90° rotation differs by {diff}");
        // 45°: area kept, corners reach out along the diagonals.
        let (d, _) = draw_on(80, 80, ShapeKind::Rectangle, (25.0, 25.0), (55.0, 55.0), 45.0, &s);
        // Coverage sampled from the distance at pixel centres runs ~0.6% low on 45° edges.
        assert!((area(&d) - 900.0).abs() < 9.0, "{}", area(&d));
        assert_eq!(a(&d, 40, 40 - 20), 255, "top corner now at the centre line");
        assert_eq!(a(&d, 26, 26), 0, "old corner is empty");
        // The outline rotates the same way.
        // Positive angles turn clockwise on screen (as transform::rotate does): right → down.
        let o = outline(&ShapeKind::Line, (40.0, 50.0), (60.0, 50.0), 90.0);
        assert!((o[1].0 - 50.0).abs() < 1e-3 && (o[1].1 - 60.0).abs() < 1e-3, "{o:?}");
        let o = outline(&ShapeKind::Rectangle, (20.0, 25.0), (40.0, 35.0), 90.0);
        assert_eq!(o.len(), 5);
        let (x0, y0, x1, y1) = bbox(&o);
        assert!((x0 - 25.0).abs() < 1e-3 && (x1 - 35.0).abs() < 1e-3 && (y0 - 20.0).abs() < 1e-3 && (y1 - 40.0).abs() < 1e-3);
    }

    #[test]
    fn rectangle_stroke_has_sharp_corners() {
        let (img, _) = draw_on(60, 60, ShapeKind::Rectangle, (10.0, 10.0), (50.0, 40.0), 0.0, &stroke_only(RED, 4.0));
        let want = 44.0 * 34.0 - 36.0 * 26.0;
        assert!((area(&img) - want).abs() < 1.0, "{} vs {want}", area(&img));
        assert_eq!(a(&img, 8, 8), 255, "miter corner is square");
        assert_eq!(a(&img, 7, 8), 0);
        assert_eq!(a(&img, 11, 11), 255);
        assert_eq!(a(&img, 12, 12), 0, "inner corner is square too");
        assert_eq!(a(&img, 30, 25), 0, "no fill");
    }

    #[test]
    fn star_stroke_has_no_gaps_and_pointed_tips() {
        let kind = ShapeKind::Star { points: 5, inner: 0.5 };
        let (img, _) = draw_on(140, 140, kind.clone(), (20.0, 20.0), (120.0, 120.0), 0.0, &stroke_only(RED, 3.0));
        let o = outline(&kind, (20.0, 20.0), (120.0, 120.0), 0.0);
        for seg in o.windows(2) {
            for i in 0..=20 {
                let t = i as f32 / 20.0;
                let (x, y) = (seg[0].0 + t * (seg[1].0 - seg[0].0), seg[0].1 + t * (seg[1].1 - seg[0].1));
                assert!(a(&img, x as u32, y as u32) > 200, "gap at {x},{y}");
            }
        }
        // The top tip's miter reaches h / sin(26.3°) ≈ 3.4 px above the vertex at y = 20; a round
        // join would only reach 1.5 px and leave this pixel under half covered.
        assert!(a(&img, 70, 18) > 200, "tip is mitred: {}", a(&img, 70, 18));
        assert_eq!(a(&img, 70, 70), 0, "centre empty");
    }

    #[test]
    fn line_and_arrow() {
        let s = stroke_only(RED, 2.0);
        let (img, _) = draw_on(40, 40, ShapeKind::Line, (10.0, 20.0), (30.0, 20.0), 0.0, &s);
        for x in 10..30 {
            assert_eq!((a(&img, x, 19), a(&img, x, 20)), (255, 255));
            assert_eq!((a(&img, x, 18), a(&img, x, 21)), (0, 0));
        }
        assert_eq!(a(&img, 9, 20), 0, "butt end");
        assert!((area(&img) - 40.0).abs() < 0.5);

        let s = stroke_only(RED, 4.0);
        let (img, r) = draw_on(100, 100, ShapeKind::Arrow { head: 20.0 }, (10.0, 50.0), (90.0, 50.0), 0.0, &s);
        assert_eq!(a(&img, 50, 50), 255, "shaft");
        assert_eq!(a(&img, 50, 54), 0, "shaft is 4 px wide");
        assert_eq!(a(&img, 72, 58), 255, "head wing (half-width 12)");
        assert!(a(&img, 88, 50) > 200, "near the tip");
        assert_eq!(a(&img, 91, 50), 0, "nothing beyond the tip");
        assert!(r.y <= 38 && r.bottom() >= 62);
        // Arrow pointing the other way via 180° rotation: head now on the left.
        let (img, _) = draw_on(100, 100, ShapeKind::Arrow { head: 20.0 }, (10.0, 50.0), (90.0, 50.0), 180.0, &s);
        assert_eq!(a(&img, 28, 58), 255);
        assert_eq!(a(&img, 72, 58), 0);
        let o = outline(&ShapeKind::Arrow { head: 20.0 }, (10.0, 50.0), (90.0, 50.0), 0.0);
        assert_eq!(o.len(), 5);
        assert!((o[2].0 - 70.0).abs() < 1e-3 && (o[2].1 - 60.0).abs() < 1e-3);
    }

    #[test]
    fn fill_and_stroke_together_and_src_over() {
        let mut img = RgbaImage::from_pixel(40, 40, Rgba([0, 0, 255, 255]));
        let style = ShapeStyle { fill: Some([255, 0, 0, 128]), stroke: Some(([0, 255, 0, 255], 2.0)) };
        draw(&mut img, &ShapeKind::Rectangle, (10.0, 10.0), (30.0, 30.0), 0.0, &style);
        let p = img.get_pixel(20, 20).0;
        assert!(p[0].abs_diff(128) <= 1 && p[2].abs_diff(127) <= 1 && p[3] == 255, "{p:?}");
        assert_eq!(img.get_pixel(10, 20).0, [0, 255, 0, 255]);
        assert_eq!(img.get_pixel(9, 20).0, [0, 255, 0, 255]);
        assert_eq!(img.get_pixel(5, 5).0, [0, 0, 255, 255]);
    }

    #[test]
    fn bounds_and_degenerate_inputs() {
        // Partly off canvas: clipped, no panic, rect inside the image.
        let (img, r) = draw_on(30, 30, ShapeKind::Ellipse, (-20.0, -20.0), (20.0, 20.0), 30.0, &stroke_only(RED, 5.0));
        assert!(r.right() <= 30 && r.bottom() <= 30 && !r.is_empty());
        for (x, y, p) in img.enumerate_pixels() {
            if p.0[3] > 0 {
                assert!(x >= r.x && x < r.right() && y >= r.y && y < r.bottom());
            }
        }
        // Fully off canvas.
        let (img, r) = draw_on(30, 30, ShapeKind::Rectangle, (100.0, 100.0), (140.0, 120.0), 0.0, &fill_only(RED));
        assert!(r.is_empty() && area(&img) == 0.0);
        // Degenerate and hostile inputs must not panic.
        let kinds = [
            ShapeKind::Rectangle,
            ShapeKind::RoundedRectangle { radius: f32::NAN },
            ShapeKind::RoundedRectangle { radius: 1e9 },
            ShapeKind::Ellipse,
            ShapeKind::Line,
            ShapeKind::Arrow { head: f32::INFINITY },
            ShapeKind::Arrow { head: -5.0 },
            ShapeKind::Polygon { sides: 0 },
            ShapeKind::Polygon { sides: u32::MAX },
            ShapeKind::Star { points: 1, inner: f32::NAN },
            ShapeKind::Star { points: 7, inner: 5.0 },
        ];
        let styles = [ShapeStyle::default(), stroke_only(RED, f32::NAN), stroke_only(RED, 1e9), stroke_only(RED, -1.0), ShapeStyle { fill: None, stroke: None }];
        for k in &kinds {
            for s in &styles {
                for (p0, p1) in [((5.0, 5.0), (5.0, 5.0)), ((5.0, 5.0), (5.0, 25.0)), ((f32::NAN, 0.0), (3.0, 3.0)), ((2.0, 3.0), (27.0, 21.0))] {
                    for ang in [0.0, 33.0, f32::NAN] {
                        for (w, h) in [(0, 0), (1, 1), (30, 30)] {
                            let mut img = RgbaImage::new(w, h);
                            let r = draw(&mut img, k, p0, p1, ang, s);
                            assert!(r.right() <= w && r.bottom() <= h);
                            let _ = outline(k, p0, p1, ang);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn big_shapes_are_fast_enough() {
        let mut img = RgbaImage::new(3000, 2000);
        let t = std::time::Instant::now();
        draw(&mut img, &ShapeKind::Ellipse, (10.0, 10.0), (2990.0, 1990.0), 10.0, &ShapeStyle { fill: Some(RED), stroke: Some(([0, 0, 0, 255], 12.0)) });
        let dt = t.elapsed();
        assert!(dt.as_secs_f32() < 5.0, "{dt:?}");
    }

    fn square_sel() -> GrayImage {
        GrayImage::from_fn(60, 60, |x, y| Luma([if (20..40).contains(&x) && (20..40).contains(&y) { 255 } else { 0 }]))
    }

    #[test]
    fn stroke_selection_positions() {
        let sel = square_sel();
        let row = |img: &RgbaImage| (14..26).map(|x| a(img, x, 30)).collect::<Vec<_>>();

        let mut img = RgbaImage::new(60, 60);
        let r = stroke_selection(&mut img, &sel, RED, 3.0, StrokePosition::Inside);
        assert_eq!(row(&img), [0, 0, 0, 0, 0, 0, 255, 255, 255, 0, 0, 0], "inside");
        assert!(r.x <= 20 && r.right() >= 40);

        let mut img = RgbaImage::new(60, 60);
        stroke_selection(&mut img, &sel, RED, 3.0, StrokePosition::Outside);
        assert_eq!(row(&img), [0, 0, 0, 255, 255, 255, 0, 0, 0, 0, 0, 0], "outside");
        assert_eq!(a(&img, 18, 18), 255, "outside corner region is filled");

        let mut img = RgbaImage::new(60, 60);
        stroke_selection(&mut img, &sel, RED, 4.0, StrokePosition::Centre);
        assert_eq!(row(&img), [0, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 0], "centre");
        assert_eq!(a(&img, 30, 30), 0);

        // A select-all strokes along the canvas edge when inside; outside there's no room.
        let all = GrayImage::from_pixel(20, 20, Luma([255]));
        let mut img = RgbaImage::new(20, 20);
        stroke_selection(&mut img, &all, RED, 2.0, StrokePosition::Inside);
        assert_eq!((a(&img, 0, 10), a(&img, 1, 10), a(&img, 2, 10)), (255, 255, 0));
        // Mismatched sizes, empty selection and bad widths do nothing.
        let mut img = RgbaImage::new(20, 20);
        assert!(stroke_selection(&mut img, &sel, RED, 3.0, StrokePosition::Inside).is_empty());
        assert!(stroke_selection(&mut img, &GrayImage::new(20, 20), RED, 3.0, StrokePosition::Inside).is_empty());
        assert!(stroke_selection(&mut img, &all, RED, f32::NAN, StrokePosition::Inside).is_empty());
        assert_eq!(area(&img), 0.0);
    }

    #[test]
    fn edt_is_exact_on_wide_grids() {
        let (w, h) = (6000, 3);
        let seeds = [(4100usize, 0usize), (4900, 2), (5003, 1), (5999, 0), (17, 2)];
        let mut seed = vec![false; w * h];
        for &(x, y) in &seeds {
            seed[y * w + x] = true;
        }
        let d = edt(&seed, w, h);
        for y in 0..h {
            for x in 0..w {
                let best = seeds
                    .iter()
                    .map(|&(sx, sy)| ((sx as f64 - x as f64).powi(2) + (sy as f64 - y as f64).powi(2)).sqrt())
                    .fold(f64::INFINITY, f64::min);
                assert!((d[y * w + x] as f64 - best).abs() < 1e-2 * best.max(1.0), "{x},{y}: {} vs {best}", d[y * w + x]);
            }
        }
    }

    #[test]
    fn edt_matches_brute_force() {
        let (w, h) = (23, 17);
        let seed: Vec<bool> = (0..w * h).map(|i| (i * 7919) % 31 == 0).collect();
        let d = edt(&seed, w, h);
        for y in 0..h {
            for x in 0..w {
                let best = (0..w * h)
                    .filter(|&i| seed[i])
                    .map(|i| (((i % w) as f32 - x as f32).powi(2) + ((i / w) as f32 - y as f32).powi(2)).sqrt())
                    .fold(f32::INFINITY, f32::min);
                assert!((d[y * w + x] - best).abs() < 1e-3, "{x},{y}: {} vs {best}", d[y * w + x]);
            }
        }
    }
}
