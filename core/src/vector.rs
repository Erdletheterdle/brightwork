//! Editable vector shapes: cubic Bézier paths with fill and stroke, their rasteriser, hit testing
//! for the node editor, and SVG export/import.
//!
//! **Model.** A [`VShape`] is a list of [`SubPath`]s of [`Node`]s whose handles are absolute
//! positions (a corner has both handles on its anchor). Segment `i` of a subpath is the cubic
//! `pos_i, handle_out_i, handle_in_{i+1}, pos_{i+1}`; a closed subpath also has the segment from
//! its last node back to the first.
//!
//! **Rendering.** Curves are flattened adaptively (well under 0.1 px of error). Fills use all
//! subpaths together (open ones implicitly closed) under the shape's [`FillRule`]. Strokes are
//! turned into geometry: one quad per flattened segment plus join pieces (miter with the SVG
//! default limit 4, round, bevel) and cap pieces, every piece wound the same way, and the union
//! is filled non-zero, so a translucent stroke never double-blends where pieces overlap.
//!
//! The rasteriser is a sparse scanline one: 16 sub-scanlines per pixel row, each resolved exactly
//! in x by a winding walk over its sorted edge crossings, so overlapping contours, holes and both
//! fill rules are exact per sub-scanline. It is not `shapes.rs`'s signed-distance kernel: that
//! measures the distance to the nearest edge of one ring, which gives ~50 % coverage along any
//! edge lying inside filled area (a same-direction inner contour under non-zero, self-overlaps,
//! overlapping stroke pieces); nor an area accumulator, which over-counts anti-aliased pixels
//! where stroke pieces overlap. Rows run in parallel in bands;
//! fill and stroke coverage are computed in the same pass, the stroke is put over the fill and
//! the result is blended src-over (straight alpha) at the shape's opacity.

use crate::blend::{BlendMode, composite_pixel};
use crate::document::Rect;
use crate::shapes::{self, ShapeKind};
use image::RgbaImage;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::f32::consts::{FRAC_PI_2, TAU};

pub type Pt = (f32, f32);

/// Maximum distance between a curve and its flattened polyline, in px.
const FLATTEN_TOL: f32 = 0.01;
/// Miter joins longer than this many half-widths become bevels (SVG's default).
const MITER_LIMIT: f32 = 4.0;
const MAX_WIDTH: f32 = 10_000.0;
/// Cubic handle length for a quarter circle of radius 1.
const KAPPA: f32 = 0.552_284_8;

// ---------------------------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------------------------

/// A path node. Handles are absolute positions; a corner node has both handles on `pos`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub pos: Pt,
    pub handle_in: Pt,
    pub handle_out: Pt,
}

impl Node {
    pub fn corner(p: Pt) -> Self {
        Node { pos: p, handle_in: p, handle_out: p }
    }
    /// A smooth node with outgoing handle `out`; the incoming handle mirrors it.
    pub fn smooth(p: Pt, out: Pt) -> Self {
        Node { pos: p, handle_in: (2.0 * p.0 - out.0, 2.0 * p.1 - out.1), handle_out: out }
    }
    pub fn is_corner(&self) -> bool {
        self.handle_in == self.pos && self.handle_out == self.pos
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubPath {
    pub nodes: Vec<Node>,
    pub closed: bool,
}

impl SubPath {
    /// Number of segments (includes the closing one when closed).
    pub fn segment_count(&self) -> usize {
        let n = self.nodes.len();
        if n < 2 { 0 } else if self.closed { n } else { n - 1 }
    }
    /// Control points of segment `i`: (start, out handle, in handle, end).
    pub fn segment(&self, i: usize) -> Option<[Pt; 4]> {
        (i < self.segment_count()).then(|| seg_pts(self, i))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FillRule {
    #[default]
    NonZero,
    EvenOdd,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineCap {
    #[default]
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineJoin {
    #[default]
    Miter,
    Round,
    Bevel,
}

/// A stroke centred on the path. `width` in px.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VStroke {
    pub color: [u8; 4],
    pub width: f32,
    pub cap: LineCap,
    pub join: LineJoin,
}

impl VStroke {
    /// Butt caps, miter joins.
    pub fn new(color: [u8; 4], width: f32) -> Self {
        VStroke { color, width, cap: LineCap::Butt, join: LineJoin::Miter }
    }
}

impl Default for VStroke {
    fn default() -> Self {
        VStroke::new([0, 0, 0, 255], 1.0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VShape {
    pub name: String,
    pub paths: Vec<SubPath>,
    pub fill: Option<[u8; 4]>,
    pub fill_rule: FillRule,
    pub stroke: Option<VStroke>,
    /// 0..1.
    pub opacity: f32,
    pub visible: bool,
}

impl Default for VShape {
    fn default() -> Self {
        VShape { name: String::new(), paths: Vec::new(), fill: Some([0, 0, 0, 255]), fill_rule: FillRule::NonZero, stroke: None, opacity: 1.0, visible: true }
    }
}

/// Shapes in paint order (last on top).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VectorLayer {
    pub shapes: Vec<VShape>,
}

/// Which part of a node was hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodePart {
    Anchor,
    HandleIn,
    HandleOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeHit {
    pub path: usize,
    pub node: usize,
    pub part: NodePart,
}

// ---------------------------------------------------------------------------------------------
// Geometry helpers
// ---------------------------------------------------------------------------------------------

fn finite(p: Pt) -> bool {
    p.0.is_finite() && p.1.is_finite()
}
fn lerp(a: Pt, b: Pt, t: f32) -> Pt {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}
fn sub(a: Pt, b: Pt) -> Pt {
    (a.0 - b.0, a.1 - b.1)
}
fn add(a: Pt, b: Pt) -> Pt {
    (a.0 + b.0, a.1 + b.1)
}
fn mul(a: Pt, s: f32) -> Pt {
    (a.0 * s, a.1 * s)
}
fn dot(a: Pt, b: Pt) -> f32 {
    a.0 * b.0 + a.1 * b.1
}
fn cross(a: Pt, b: Pt) -> f32 {
    a.0 * b.1 - a.1 * b.0
}
fn len(a: Pt) -> f32 {
    dot(a, a).sqrt()
}
fn dist(a: Pt, b: Pt) -> f32 {
    len(sub(a, b))
}
fn unit(a: Pt) -> Pt {
    let l = len(a);
    if l > 0.0 { mul(a, 1.0 / l) } else { (0.0, 0.0) }
}
/// Distance from `p` to segment `a`–`b`, and the parameter of the closest point.
fn seg_dist(p: Pt, a: Pt, b: Pt) -> (f32, f32) {
    let e = sub(b, a);
    let l2 = dot(e, e);
    let t = if l2 > 0.0 { (dot(sub(p, a), e) / l2).clamp(0.0, 1.0) } else { 0.0 };
    (dist(p, add(a, mul(e, t))), t)
}

fn seg_pts(sp: &SubPath, i: usize) -> [Pt; 4] {
    let n = sp.nodes.len();
    let (a, b) = (&sp.nodes[i], &sp.nodes[(i + 1) % n]);
    [a.pos, a.handle_out, b.handle_in, b.pos]
}
fn is_line(c: &[Pt; 4]) -> bool {
    c[1] == c[0] && c[2] == c[3]
}

/// de Casteljau split of a cubic at `t`.
fn split(c: [Pt; 4], t: f32) -> ([Pt; 4], [Pt; 4]) {
    let (ab, bc, cd) = (lerp(c[0], c[1], t), lerp(c[1], c[2], t), lerp(c[2], c[3], t));
    let (abc, bcd) = (lerp(ab, bc, t), lerp(bc, cd, t));
    let p = lerp(abc, bcd, t);
    ([c[0], ab, abc, p], [p, bcd, cd, c[3]])
}
fn eval(c: &[Pt; 4], t: f32) -> Pt {
    let u = 1.0 - t;
    let (a, b, cc, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    (a * c[0].0 + b * c[1].0 + cc * c[2].0 + d * c[3].0, a * c[0].1 + b * c[1].1 + cc * c[2].1 + d * c[3].1)
}
fn deriv(c: &[Pt; 4], t: f32) -> Pt {
    let u = 1.0 - t;
    let d0 = mul(sub(c[1], c[0]), 3.0 * u * u);
    let d1 = mul(sub(c[2], c[1]), 6.0 * u * t);
    let d2 = mul(sub(c[3], c[2]), 3.0 * t * t);
    add(add(d0, d1), d2)
}

/// Flatten a cubic; `out` gets every point after the start with its curve parameter.
fn flatten_cubic(c: [Pt; 4], tol: f32, out: &mut impl FnMut(Pt, f32)) {
    if is_line(&c) {
        out(c[3], 1.0);
        return;
    }
    fn rec(c: [Pt; 4], t0: f32, t1: f32, tol: f32, depth: u32, out: &mut impl FnMut(Pt, f32)) {
        let flat = !c.iter().all(|&p| finite(p)) || {
            // The curve stays within 3/4 of the control points' distance from the chord.
            let d = seg_dist(c[1], c[0], c[3]).0.max(seg_dist(c[2], c[0], c[3]).0);
            d * 0.75 <= tol
        };
        if flat || depth >= 16 {
            out(c[3], t1);
            return;
        }
        let (l, r) = split(c, 0.5);
        let tm = (t0 + t1) / 2.0;
        rec(l, t0, tm, tol, depth + 1, out);
        rec(r, tm, t1, tol, depth + 1, out);
    }
    rec(c, 0.0, 1.0, tol, 0, out);
}

/// A flattened subpath. `node[i]` tells whether point i is a path node (joins there use the
/// stroke's join; points inside curves are bevelled).
struct Flat {
    pts: Vec<Pt>,
    node: Vec<bool>,
    closed: bool,
}

fn flatten_sub(sp: &SubPath, tol: f32) -> Flat {
    let mut pts: Vec<Pt> = Vec::new();
    let mut node: Vec<bool> = Vec::new();
    if let Some(first) = sp.nodes.first() {
        pts.push(first.pos);
        node.push(true);
        for i in 0..sp.segment_count() {
            flatten_cubic(seg_pts(sp, i), tol, &mut |p, _| {
                pts.push(p);
                node.push(false);
            });
            *node.last_mut().unwrap() = true;
        }
    }
    let closed = sp.closed && sp.nodes.len() >= 2;
    // Drop near-duplicate neighbours (merging their node flags), and the closing repeat.
    let mut fp: Vec<Pt> = Vec::with_capacity(pts.len());
    let mut fnode: Vec<bool> = Vec::with_capacity(pts.len());
    for (p, n) in pts.into_iter().zip(node) {
        if let Some(&l) = fp.last()
            && dist(l, p) < 1e-5
        {
            *fnode.last_mut().unwrap() |= n;
            continue;
        }
        fp.push(p);
        fnode.push(n);
    }
    if closed && fp.len() > 1 && dist(fp[0], fp[fp.len() - 1]) < 1e-5 {
        fp.pop();
        let n = fnode.pop().unwrap();
        fnode[0] |= n;
    }
    Flat { pts: fp, node: fnode, closed }
}

fn signed_area(p: &[Pt]) -> f32 {
    let n = p.len();
    (0..n).map(|i| cross(p[i], p[(i + 1) % n])).sum::<f32>() / 2.0
}

fn disk(c: Pt, r: f32) -> Vec<Pt> {
    let n = shapes::arc_segments(r, TAU).max(8);
    (0..n).map(|i| {
        let a = TAU * i as f32 / n as f32;
        (c.0 + r * a.cos(), c.1 + r * a.sin())
    })
    .collect()
}

fn valid_stroke(s: &Option<VStroke>) -> Option<(VStroke, f32)> {
    let s = s.as_ref()?;
    (s.color[3] > 0 && s.width.is_finite() && s.width > 0.0).then(|| (s.clone(), s.width.min(MAX_WIDTH) / 2.0))
}

/// The stroke of one flattened subpath as polygons, all wound positively.
fn stroke_pieces(f: &Flat, st: &VStroke, h: f32, out: &mut Vec<Vec<Pt>>) {
    let p = &f.pts;
    let n = p.len();
    let mut push = |mut poly: Vec<Pt>| {
        let a = signed_area(&poly);
        if a.abs() < 1e-9 || !poly.iter().all(|&q| finite(q)) {
            return;
        }
        if a < 0.0 {
            poly.reverse();
        }
        out.push(poly);
    };
    if n == 0 {
        return;
    }
    if n == 1 {
        let c = p[0];
        match st.cap {
            LineCap::Round => push(disk(c, h)),
            LineCap::Square => push(vec![(c.0 - h, c.1 - h), (c.0 + h, c.1 - h), (c.0 + h, c.1 + h), (c.0 - h, c.1 + h)]),
            LineCap::Butt => {}
        }
        return;
    }
    let nrm = |d: Pt| (-d.1, d.0);
    let segs = if f.closed { n } else { n - 1 };
    for i in 0..segs {
        let (a, b) = (p[i], p[(i + 1) % n]);
        let o = mul(nrm(unit(sub(b, a))), h);
        push(vec![add(a, o), add(b, o), sub(b, o), sub(a, o)]);
    }
    let mut join = |a: Pt, v: Pt, b: Pt, is_node: bool| {
        let (d0, d1) = (unit(sub(v, a)), unit(sub(b, v)));
        let (cr, dt) = (cross(d0, d1), dot(d0, d1));
        if cr.abs() < 1e-6 && dt > 0.0 {
            return;
        }
        let style = if is_node { st.join } else { LineJoin::Bevel };
        let s = if cr >= 0.0 { 1.0 } else { -1.0 };
        let (o0, o1) = (mul(nrm(d0), -s), mul(nrm(d1), -s));
        let (p0, p1) = (add(v, mul(o0, h)), add(v, mul(o1, h)));
        match style {
            LineJoin::Round => push(disk(v, h)),
            LineJoin::Miter if (2.0 / (1.0 + dt).max(1e-12)).sqrt() <= MITER_LIMIT => {
                let tip = add(v, mul(add(o0, o1), h / (1.0 + dt)));
                push(vec![v, p0, tip, p1]);
            }
            _ => push(vec![v, p0, p1]),
        }
    };
    if f.closed {
        for i in 0..n {
            join(p[(i + n - 1) % n], p[i], p[(i + 1) % n], f.node[i]);
        }
    } else {
        for i in 1..n - 1 {
            join(p[i - 1], p[i], p[i + 1], f.node[i]);
        }
        for (e, d) in [(p[0], unit(sub(p[0], p[1]))), (p[n - 1], unit(sub(p[n - 1], p[n - 2])))] {
            // `d` points outward from the end.
            let o = mul(nrm(d), h);
            match st.cap {
                LineCap::Round => push(disk(e, h)),
                LineCap::Square => {
                    let f = add(e, mul(d, h));
                    push(vec![add(e, o), add(f, o), sub(f, o), sub(e, o)]);
                }
                LineCap::Butt => {}
            }
        }
    }
}

fn bbox_of<'a>(it: impl Iterator<Item = &'a Pt>) -> Option<(f32, f32, f32, f32)> {
    let b = it.filter(|p| finite(**p)).fold((f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY), |b, q| {
        (b.0.min(q.0), b.1.min(q.1), b.2.max(q.0), b.3.max(q.1))
    });
    (b.0 <= b.2).then_some(b)
}
fn bbox_union(a: Option<(f32, f32, f32, f32)>, b: Option<(f32, f32, f32, f32)>) -> Option<(f32, f32, f32, f32)> {
    match (a, b) {
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))),
        (a, None) => a,
        (None, b) => b,
    }
}

/// Fill rings and stroke polygons of a shape, in shape coordinates.
struct Geometry {
    fill: Vec<Vec<Pt>>,
    stroke: Vec<Vec<Pt>>,
}

fn geometry(shape: &VShape, want_fill: bool, want_stroke: bool) -> Geometry {
    let flats: Vec<Flat> = shape.paths.iter().map(|sp| flatten_sub(sp, FLATTEN_TOL)).collect();
    let mut g = Geometry { fill: Vec::new(), stroke: Vec::new() };
    if want_fill {
        g.fill = flats.iter().filter(|f| f.pts.len() >= 3).map(|f| f.pts.clone()).collect();
    }
    if want_stroke && let Some((st, h)) = valid_stroke(&shape.stroke) {
        for f in &flats {
            stroke_pieces(f, &st, h, &mut g.stroke);
        }
    }
    g
}

impl VShape {
    /// A shape with the default style (black fill, no stroke).
    pub fn new(name: impl Into<String>, paths: Vec<SubPath>) -> Self {
        VShape { name: name.into(), paths, ..Default::default() }
    }

    /// One subpath through `points` with corner nodes.
    pub fn from_polygon(points: &[Pt], closed: bool) -> Self {
        let sp = SubPath { nodes: points.iter().map(|&p| Node::corner(p)).collect(), closed };
        VShape::new(if closed { "Polygon" } else { "Polyline" }, vec![sp])
    }

    /// The vector equivalent of a `shapes::draw` shape (same box/end-point and rotation
    /// conventions). Ellipses and rounded corners are true cubics (κ = 0.5523). As in
    /// `shapes::draw`, a Line is stroked (with `stroke`, or the fill colour at 1 px) and an Arrow
    /// is a filled outline in the stroke colour (or the fill colour at 1 px).
    pub fn from_kind(kind: &ShapeKind, p0: Pt, p1: Pt, angle_deg: f32, fill: Option<[u8; 4]>, stroke: Option<VStroke>) -> Self {
        let name = match kind {
            ShapeKind::Rectangle => "Rectangle",
            ShapeKind::RoundedRectangle { .. } => "Rounded rectangle",
            ShapeKind::Ellipse => "Ellipse",
            ShapeKind::Line => "Line",
            ShapeKind::Arrow { .. } => "Arrow",
            ShapeKind::Polygon { .. } => "Polygon",
            ShapeKind::Star { .. } => "Star",
        };
        let mut s = VShape { name: name.into(), fill, stroke: stroke.clone(), ..Default::default() };
        if !finite(p0) || !finite(p1) {
            s.paths.clear();
            return s;
        }
        let line_paint = || match &stroke {
            Some(st) if st.color[3] > 0 && st.width.is_finite() && st.width > 0.0 => Some(st.clone()),
            _ => fill.map(|c| VStroke::new(c, 1.0)),
        };
        match kind {
            ShapeKind::Line => {
                let (a, b) = shapes::line_ends(p0, p1, angle_deg);
                s.paths = vec![SubPath { nodes: vec![Node::corner(a), Node::corner(b)], closed: false }];
                s.fill = None;
                s.stroke = line_paint();
            }
            ShapeKind::Arrow { .. } => {
                let (a, b) = shapes::line_ends(p0, p1, angle_deg);
                let paint = line_paint();
                let poly = paint.as_ref().map(|st| shapes::line_polygon(kind, a, b, st.width.min(MAX_WIDTH))).unwrap_or_default();
                s.paths = vec![SubPath { nodes: poly.into_iter().map(Node::corner).collect(), closed: true }];
                s.fill = paint.map(|st| st.color);
                s.stroke = None;
            }
            _ => {
                let (x0, x1) = (p0.0.min(p1.0), p0.0.max(p1.0));
                let (y0, y1) = (p0.1.min(p1.1), p0.1.max(p1.1));
                let sp = match kind {
                    ShapeKind::Ellipse => ellipse_path(((x0 + x1) / 2.0, (y0 + y1) / 2.0), (x1 - x0) / 2.0, (y1 - y0) / 2.0),
                    ShapeKind::RoundedRectangle { radius } => {
                        let r = if radius.is_finite() { radius.clamp(0.0, ((x1 - x0) / 2.0).min((y1 - y0) / 2.0)) } else { 0.0 };
                        round_rect_path(x0, y0, x1, y1, r, r)
                    }
                    _ => SubPath { nodes: shapes::closed_polygon_local(kind, p0, p1).unwrap_or_default().into_iter().map(Node::corner).collect(), closed: true },
                };
                s.paths = vec![sp];
                let rot = shapes::rotator(((p0.0 + p1.0) / 2.0, (p0.1 + p1.1) / 2.0), angle_deg);
                s.transform(rot);
            }
        }
        s
    }

    /// Apply `f` to every anchor and handle (move/scale/rotate/any affine map).
    pub fn transform(&mut self, f: impl Fn(Pt) -> Pt) {
        for sp in &mut self.paths {
            for n in &mut sp.nodes {
                n.pos = f(n.pos);
                n.handle_in = f(n.handle_in);
                n.handle_out = f(n.handle_out);
            }
        }
    }

    /// Painted bounds (min x, min y, max x, max y), including the stroke with its joins and caps.
    /// `None` when nothing would paint.
    pub fn bounds(&self) -> Option<(f32, f32, f32, f32)> {
        let g = geometry(self, self.fill.is_some_and(|c| c[3] > 0), true);
        bbox_union(bbox_of(g.fill.iter().flatten()), bbox_of(g.stroke.iter().flatten()))
    }

    /// Bounds of the path itself (anchors and curves, no stroke), e.g. for a transform box.
    pub fn path_bounds(&self) -> Option<(f32, f32, f32, f32)> {
        let flats: Vec<Flat> = self.paths.iter().map(|sp| flatten_sub(sp, FLATTEN_TOL)).collect();
        bbox_of(flats.iter().flat_map(|f| f.pts.iter()))
    }
}

/// Closed ellipse of 4 cubics starting at the rightmost point, clockwise on screen.
// ---------------------------------------------------------------------------------------------
// Boolean operations
// ---------------------------------------------------------------------------------------------

/// How shapes combine (the list's order is bottom to top).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoolOp {
    /// Everything any shape covers.
    Unite,
    /// The shapes below, minus the top shape.
    Subtract,
    /// Only where all the shapes overlap.
    Intersect,
    /// Where an odd number of shapes overlap (overlaps become holes).
    Exclude,
}

impl BoolOp {
    pub const ALL: [BoolOp; 4] = [BoolOp::Unite, BoolOp::Subtract, BoolOp::Intersect, BoolOp::Exclude];
    pub fn name(self) -> &'static str {
        match self {
            BoolOp::Unite => "Unite",
            BoolOp::Subtract => "Subtract top shape",
            BoolOp::Intersect => "Keep only the overlap",
            BoolOp::Exclude => "Cut out the overlap",
        }
    }
}

type Rings = Vec<Vec<[f64; 2]>>;

/// A shape's filled area as clean outlines (outer edges and holes wound opposite ways).
fn area_of(shape: &VShape) -> Rings {
    use i_overlay::float::simplify::SimplifyShape;
    let rings: Rings = shape
        .paths
        .iter()
        .map(|sp| flatten_sub(sp, 0.15).pts.iter().map(|p| [p.0 as f64, p.1 as f64]).collect::<Vec<_>>())
        .filter(|r| r.len() >= 3)
        .collect();
    if rings.is_empty() {
        return vec![];
    }
    let rule = match shape.fill_rule {
        FillRule::NonZero => i_overlay::core::fill_rule::FillRule::NonZero,
        FillRule::EvenOdd => i_overlay::core::fill_rule::FillRule::EvenOdd,
    };
    rings.simplify_shape(rule).into_iter().flatten().collect()
}

fn overlay(a: &Rings, b: &Rings, op: i_overlay::core::overlay_rule::OverlayRule) -> Rings {
    use i_overlay::float::single::SingleFloatOverlay;
    a.overlay(b, op, i_overlay::core::fill_rule::FillRule::NonZero).into_iter().flatten().collect()
}

/// Combine shapes (bottom first) into one, styled like the bottom shape. None if fewer than two.
/// The result's edges are straight segments between many points (curves are followed closely).
pub fn combine(shapes: &[VShape], op: BoolOp) -> Option<VShape> {
    use i_overlay::core::overlay_rule::OverlayRule as R;
    if shapes.len() < 2 {
        return None;
    }
    let areas: Vec<Rings> = shapes.iter().map(area_of).collect();
    let fold = |rule: R, list: &[Rings]| list[1..].iter().fold(list[0].clone(), |acc, b| overlay(&acc, b, rule));
    let rings = match op {
        BoolOp::Unite => fold(R::Union, &areas),
        BoolOp::Intersect => fold(R::Intersect, &areas),
        BoolOp::Exclude => fold(R::Xor, &areas),
        BoolOp::Subtract => {
            let (top, rest) = areas.split_last().expect("two or more");
            overlay(&fold(R::Union, rest), top, R::Difference)
        }
    };
    let paths = rings
        .into_iter()
        .filter(|r| r.len() >= 3)
        .map(|r| fit_ring(&r.into_iter().map(|p| (p[0] as f32, p[1] as f32)).collect::<Vec<_>>(), 0.5))
        .collect();
    let base = &shapes[0];
    Some(VShape { name: match op {
        BoolOp::Unite => "United shape",
        BoolOp::Subtract => "Cut shape",
        BoolOp::Intersect => "Overlap",
        BoolOp::Exclude => "Shape with holes",
    }
    .to_string(), paths, fill_rule: FillRule::NonZero, ..base.clone() })
}

// --- Curve fitting: dense outlines back into a few smooth curves ----------------------------

/// Bézier basis weights.
fn bern(u: f32) -> [f32; 4] {
    let v = 1.0 - u;
    [v * v * v, 3.0 * u * v * v, 3.0 * u * u * v, u * u * u]
}

fn chord_params(pts: &[Pt]) -> Vec<f32> {
    let mut u = vec![0.0];
    for i in 1..pts.len() {
        u.push(u[i - 1] + dist(pts[i - 1], pts[i]));
    }
    let total = *u.last().unwrap_or(&1.0);
    if total > 0.0 {
        u.iter_mut().for_each(|x| *x /= total);
    }
    u
}

/// Least-squares cubic through `pts` with the given end tangents (t1 forward at the start,
/// t2 backward at the end).
fn fit_one(pts: &[Pt], u: &[f32], t1: Pt, t2: Pt) -> [Pt; 4] {
    let (p0, p3) = (pts[0], pts[pts.len() - 1]);
    let (mut c00, mut c01, mut c11, mut x0, mut x1) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for (p, &t) in pts.iter().zip(u) {
        let b = bern(t);
        let a1 = mul(t1, b[1]);
        let a2 = mul(t2, b[2]);
        c00 += dot(a1, a1);
        c01 += dot(a1, a2);
        c11 += dot(a2, a2);
        let tmp = sub(*p, add(mul(p0, b[0] + b[1]), mul(p3, b[2] + b[3])));
        x0 += dot(a1, tmp);
        x1 += dot(a2, tmp);
    }
    let det = c00 * c11 - c01 * c01;
    let seg = dist(p0, p3);
    let (mut al, mut ar) = if det.abs() > 1e-9 { ((x0 * c11 - x1 * c01) / det, (c00 * x1 - c01 * x0) / det) } else { (seg / 3.0, seg / 3.0) };
    let eps = 1e-6 * seg.max(1.0);
    if al < eps || ar < eps || al > seg * 4.0 || ar > seg * 4.0 {
        al = seg / 3.0;
        ar = seg / 3.0;
    }
    [p0, add(p0, mul(t1, al)), add(p3, mul(t2, ar)), p3]
}

/// Worst distance of the points from the curve, and where.
fn fit_error(pts: &[Pt], u: &[f32], c: &[Pt; 4]) -> (f32, usize) {
    let mut worst = (0.0, pts.len() / 2);
    for i in 1..pts.len() - 1 {
        let d = dist(eval(c, u[i]), pts[i]);
        if d > worst.0 {
            worst = (d, i);
        }
    }
    worst
}

/// Newton step: better curve parameters for each point.
fn reparam(pts: &[Pt], u: &mut [f32], c: &[Pt; 4]) {
    for (p, t) in pts.iter().zip(u.iter_mut()) {
        let q = eval(c, *t);
        let d1 = deriv(c, *t);
        // second derivative
        let v = 1.0 - *t;
        let d2 = add(mul(add(sub(c[2], mul(c[1], 2.0)), c[0]), 6.0 * v), mul(add(sub(c[3], mul(c[2], 2.0)), c[1]), 6.0 * *t));
        let diff = sub(q, *p);
        let den = dot(d1, d1) + dot(diff, d2);
        if den.abs() > 1e-12 {
            *t = (*t - dot(diff, d1) / den).clamp(0.0, 1.0);
        }
    }
}

fn fit_run(pts: &[Pt], t1: Pt, t2: Pt, err: f32, depth: u32, out: &mut Vec<[Pt; 4]>) {
    let (p0, p3) = (pts[0], pts[pts.len() - 1]);
    // a straight run stays a straight line
    if pts.len() <= 2 || pts.iter().all(|&p| seg_dist(p, p0, p3).0 <= err * 0.5) {
        out.push([p0, p0, p3, p3]);
        return;
    }
    let mut u = chord_params(pts);
    let mut c = fit_one(pts, &u, t1, t2);
    let (mut e, mut split) = fit_error(pts, &u, &c);
    if e > err && e < err * 8.0 {
        for _ in 0..6 {
            reparam(pts, &mut u, &c);
            c = fit_one(pts, &u, t1, t2);
            (e, split) = fit_error(pts, &u, &c);
            if e <= err {
                break;
            }
        }
    }
    if e <= err || depth > 14 || pts.len() < 4 {
        out.push(c);
        return;
    }
    let split = split.clamp(1, pts.len() - 2);
    let tc = unit(sub(pts[split - 1], pts[split + 1]));
    fit_run(&pts[..=split], t1, tc, err, depth + 1, out);
    fit_run(&pts[split..], mul(tc, -1.0), t2, err, depth + 1, out);
}

/// A closed outline (many points) as a path of few smooth curves, corners kept sharp.
fn fit_ring(ring: &[Pt], err: f32) -> SubPath {
    let n = ring.len();
    if n < 4 {
        return SubPath { nodes: ring.iter().map(|&p| Node::corner(p)).collect(), closed: true };
    }
    // corners: where the outline turns sharply (more than ~35°)
    let turn = |i: usize| {
        let (a, b, c) = (ring[(i + n - 1) % n], ring[i], ring[(i + 1) % n]);
        let (d1, d2) = (unit(sub(b, a)), unit(sub(c, b)));
        dot(d1, d2) < 0.82
    };
    let corners: Vec<usize> = (0..n).filter(|&i| turn(i)).collect();
    let mut curves: Vec<[Pt; 4]> = vec![];
    if corners.is_empty() {
        // one smooth loop, starting and ending at point 0 with the same tangent
        let mut pts = ring.to_vec();
        pts.push(ring[0]);
        let tc = unit(sub(ring[1], ring[n - 1]));
        fit_run(&pts, tc, mul(tc, -1.0), err, 0, &mut curves);
    } else {
        for k in 0..corners.len() {
            let (a, b) = (corners[k], corners[(k + 1) % corners.len()]);
            let len = if b > a { b - a } else { b + n - a };
            let pts: Vec<Pt> = (0..=len).map(|j| ring[(a + j) % n]).collect();
            let t1 = unit(sub(pts[1], pts[0]));
            let t2 = unit(sub(pts[pts.len() - 2], pts[pts.len() - 1]));
            fit_run(&pts, t1, t2, err, 0, &mut curves);
        }
    }
    // curves → nodes: each node takes the incoming curve's second handle and the outgoing one's first
    let m = curves.len();
    let nodes = (0..m)
        .map(|i| {
            let prev = &curves[(i + m - 1) % m];
            let cur = &curves[i];
            Node { pos: cur[0], handle_in: prev[2], handle_out: cur[1] }
        })
        .collect();
    SubPath { nodes, closed: true }
}

pub fn ellipse_path(c: Pt, rx: f32, ry: f32) -> SubPath {
    let nodes = (0..4)
        .map(|i| {
            let a = FRAC_PI_2 * i as f32;
            let (s, co) = a.sin_cos();
            let pos = (c.0 + rx * co, c.1 + ry * s);
            let d = (-rx * s * KAPPA, ry * co * KAPPA);
            Node { pos, handle_in: sub(pos, d), handle_out: add(pos, d) }
        })
        .collect();
    SubPath { nodes, closed: true }
}

/// Closed rectangle with elliptical corners of radii `rx`, `ry` (0 = sharp), clockwise.
pub fn round_rect_path(x0: f32, y0: f32, x1: f32, y1: f32, rx: f32, ry: f32) -> SubPath {
    if rx <= 0.0 || ry <= 0.0 {
        return SubPath { nodes: vec![Node::corner((x0, y0)), Node::corner((x1, y0)), Node::corner((x1, y1)), Node::corner((x0, y1))], closed: true };
    }
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    let n = |p: Pt, hin: Pt, hout: Pt| Node { pos: p, handle_in: hin, handle_out: hout };
    let nodes = vec![
        n((x1 - rx, y0), (x1 - rx, y0), (x1 - rx + kx, y0)),
        n((x1, y0 + ry), (x1, y0 + ry - ky), (x1, y0 + ry)),
        n((x1, y1 - ry), (x1, y1 - ry), (x1, y1 - ry + ky)),
        n((x1 - rx, y1), (x1 - rx + kx, y1), (x1 - rx, y1)),
        n((x0 + rx, y1), (x0 + rx, y1), (x0 + rx - kx, y1)),
        n((x0, y1 - ry), (x0, y1 - ry + ky), (x0, y1 - ry)),
        n((x0, y0 + ry), (x0, y0 + ry), (x0, y0 + ry - ky)),
        n((x0 + rx, y0), (x0 + rx - kx, y0), (x0 + rx, y0)),
    ];
    SubPath { nodes, closed: true }
}

// ---------------------------------------------------------------------------------------------
// Rasterising
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Edge {
    x0: f32,
    y0: f32,
    y1: f32,
    /// +1 going down, -1 going up.
    dir: i32,
    /// dx/dy.
    slope: f32,
}

/// Edges of closed rings, shifted by (-ox, -oy), sorted by top.
fn ring_edges(rings: &[Vec<Pt>], ox: f32, oy: f32) -> Vec<Edge> {
    let mut v = Vec::new();
    for r in rings {
        let n = r.len();
        for i in 0..n {
            let (a, b) = (r[i], r[(i + 1) % n]);
            if !finite(a) || !finite(b) || a.1 == b.1 {
                continue;
            }
            let (a, b) = ((a.0 - ox, a.1 - oy), (b.0 - ox, b.1 - oy));
            let (t, u, dir) = if a.1 < b.1 { (a, b, 1) } else { (b, a, -1) };
            v.push(Edge { x0: t.0, y0: t.1, y1: u.1, dir, slope: (u.0 - t.0) / (u.1 - t.1) });
        }
    }
    v.sort_by(|a, b| a.y0.total_cmp(&b.y0));
    v
}

/// Sub-scanlines per pixel row. Each is resolved exactly in x (winding walk over sorted
/// crossings), so overlapping contours and both fill rules are exact per sub-scanline.
const SUB: usize = 16;

/// Coverage of one pixel row: a difference buffer of `w + 2` cells whose prefix sum is each
/// pixel's covered fraction.
struct Acc {
    acc: Vec<f32>,
    lo: usize,
    hi: usize,
    cross: Vec<(f32, i32)>,
}

impl Acc {
    fn new(w: usize) -> Self {
        Acc { acc: vec![0.0; w + 2], lo: usize::MAX, hi: 0, cross: Vec::new() }
    }
    fn clear(&mut self) {
        if self.lo <= self.hi {
            let end = (self.hi + 1).min(self.acc.len() - 1);
            self.acc[self.lo..=end].fill(0.0);
        }
        self.lo = usize::MAX;
        self.hi = 0;
    }
    /// Add `wgt` × the overlap of [a, b) with every pixel (local x).
    #[inline]
    fn span(&mut self, a: f32, b: f32, wgt: f32) {
        let w = (self.acc.len() - 2) as f32;
        let (a, b) = (a.clamp(0.0, w), b.clamp(0.0, w));
        if b <= a {
            return;
        }
        let ia = a as usize;
        let fa = a - ia as f32;
        self.acc[ia] += wgt * (1.0 - fa);
        self.acc[ia + 1] += wgt * fa;
        let ib = b as usize;
        let fb = b - ib as f32;
        self.acc[ib] -= wgt * (1.0 - fb);
        self.acc[ib + 1] -= wgt * fb;
        self.lo = self.lo.min(ia);
        self.hi = self.hi.max(ib);
    }
    /// Accumulate the row [y, y + 1) of the area inside `edges` under the rule.
    fn row(&mut self, edges: &[Edge], y: f32, x0: f32, evenodd: bool) {
        const WGT: f32 = 1.0 / SUB as f32;
        for k in 0..SUB {
            let ys = y + (k as f32 + 0.5) * WGT;
            self.cross.clear();
            for e in edges {
                if e.y0 <= ys && ys < e.y1 {
                    self.cross.push((e.x0 + (ys - e.y0) * e.slope - x0, e.dir));
                }
            }
            if self.cross.len() < 2 {
                continue;
            }
            let mut cross = std::mem::take(&mut self.cross);
            cross.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            let inside = |w: i32| if evenodd { w & 1 != 0 } else { w != 0 };
            let (mut wind, mut start) = (0, 0.0);
            for &(x, d) in &cross {
                let was = inside(wind);
                wind += d;
                let now = inside(wind);
                if !was && now {
                    start = x;
                } else if was && !now {
                    self.span(start, x, WGT);
                }
            }
            self.cross = cross;
        }
    }
}

const BAND: usize = 16;

/// Paint one shape onto `img`, whose pixel (0, 0) is at (ox, oy) in shape space.
fn paint_shape(img: &mut RgbaImage, shape: &VShape, ox: f32, oy: f32) -> Rect {
    let (w, h) = img.dimensions();
    let opacity = if shape.opacity.is_finite() { shape.opacity.clamp(0.0, 1.0) } else { 1.0 };
    if !shape.visible || w == 0 || h == 0 || opacity <= 0.0 {
        return Rect::default();
    }
    let fill = shape.fill.filter(|c| c[3] > 0);
    let stroke = valid_stroke(&shape.stroke);
    if fill.is_none() && stroke.is_none() {
        return Rect::default();
    }
    let g = geometry(shape, fill.is_some(), true);
    let Some(bb) = bbox_union(bbox_of(g.fill.iter().flatten()), bbox_of(g.stroke.iter().flatten())) else { return Rect::default() };
    let rect = Rect::from_f32_clipped(bb.0 - ox, bb.1 - oy, bb.2 - ox, bb.3 - oy, w, h);
    if rect.is_empty() {
        return rect;
    }
    let fe = ring_edges(&g.fill, ox, oy);
    let se = ring_edges(&g.stroke, ox, oy);
    let fill_c = fill.unwrap_or([0; 4]);
    let stroke_c = stroke.as_ref().map_or([0; 4], |s| s.0.color);
    let evenodd = shape.fill_rule == FillRule::EvenOdd;
    let rw = rect.w as usize;
    let stride = w as usize * 4;
    let x0 = rect.x as f32;
    let rows = &mut (**img)[rect.y as usize * stride..rect.bottom() as usize * stride];
    rows.par_chunks_mut(stride * BAND).enumerate().for_each_init(
        || (Acc::new(rw), Acc::new(rw), Vec::new(), Vec::new()),
        |(af, ast, bf, bs), (bi, chunk)| {
            let top = (rect.y as usize + bi * BAND) as f32;
            let bot = top + (chunk.len() / stride) as f32;
            let collect = |edges: &[Edge], into: &mut Vec<Edge>| {
                into.clear();
                for e in edges {
                    if e.y0 >= bot {
                        break;
                    }
                    if e.y1 > top {
                        into.push(*e);
                    }
                }
            };
            collect(&fe, bf);
            collect(&se, bs);
            if bf.is_empty() && bs.is_empty() {
                return;
            }
            for (ri, row) in chunk.chunks_mut(stride).enumerate() {
                let y = top + ri as f32;
                af.row(bf, y, x0, evenodd);
                ast.row(bs, y, x0, false);
                let lo = af.lo.min(ast.lo);
                if lo > rw {
                    continue;
                }
                let hi = if af.lo <= af.hi { af.hi } else { 0 }.max(if ast.lo <= ast.hi { ast.hi } else { 0 });
                let (mut sf, mut ss) = (0.0f32, 0.0f32);
                for k in lo..rw {
                    sf += af.acc[k];
                    ss += ast.acc[k];
                    if k > hi && sf.abs() < 1e-4 && ss.abs() < 1e-4 {
                        break;
                    }
                    let mut cf = sf.clamp(0.0, 1.0);
                    let mut cs = ss.clamp(0.0, 1.0);
                    if cf < 1.0 / 512.0 {
                        cf = 0.0;
                    } else if cf > 1.0 - 1.0 / 512.0 {
                        cf = 1.0;
                    }
                    if cs < 1.0 / 512.0 {
                        cs = 0.0;
                    } else if cs > 1.0 - 1.0 / 512.0 {
                        cs = 1.0;
                    }
                    if cf == 0.0 && cs == 0.0 {
                        continue;
                    }
                    let (src, a) = if cs == 0.0 {
                        (fill_c, cf)
                    } else if cf == 0.0 {
                        (stroke_c, cs)
                    } else {
                        let base = [fill_c[0], fill_c[1], fill_c[2], (fill_c[3] as f32 * cf).round() as u8];
                        (composite_pixel(base, stroke_c, cs, BlendMode::Normal), 1.0)
                    };
                    let i = (rect.x as usize + k) * 4;
                    let px = &mut row[i..i + 4];
                    let out = composite_pixel([px[0], px[1], px[2], px[3]], src, a * opacity, BlendMode::Normal);
                    px.copy_from_slice(&out);
                }
                af.clear();
                ast.clear();
            }
        },
    );
    rect
}

/// Draw one shape onto `img` (src-over, straight alpha). Hidden shapes draw nothing. Returns the
/// rect that may have changed.
pub fn render_into(img: &mut RgbaImage, shape: &VShape) -> Rect {
    paint_shape(img, shape, 0.0, 0.0)
}

/// The whole layer on a transparent `w`×`h` canvas.
pub fn render(layer: &VectorLayer, w: u32, h: u32) -> RgbaImage {
    render_region(layer, Rect::new(0, 0, w, h))
}

/// Just `rect` of the layer (same pixels as cropping `render`), as a `rect.w`×`rect.h` image.
pub fn render_region(layer: &VectorLayer, rect: Rect) -> RgbaImage {
    let mut img = RgbaImage::new(rect.w, rect.h);
    for s in &layer.shapes {
        paint_shape(&mut img, s, rect.x as f32, rect.y as f32);
    }
    img
}

// ---------------------------------------------------------------------------------------------
// Hit testing and node editing
// ---------------------------------------------------------------------------------------------

fn winding(rings: &[Vec<Pt>], p: Pt) -> i32 {
    let mut w = 0;
    for r in rings {
        let n = r.len();
        for i in 0..n {
            let (a, b) = (r[i], r[(i + 1) % n]);
            if (a.1 <= p.1) != (b.1 <= p.1) {
                let x = a.0 + (p.1 - a.1) / (b.1 - a.1) * (b.0 - a.0);
                if x > p.0 {
                    w += if b.1 > a.1 { 1 } else { -1 };
                }
            }
        }
    }
    w
}

fn polyline_dist(f: &Flat, p: Pt) -> f32 {
    let n = f.pts.len();
    if n == 1 {
        return dist(p, f.pts[0]);
    }
    let segs = if f.closed { n } else { n.saturating_sub(1) };
    (0..segs).map(|i| seg_dist(p, f.pts[i], f.pts[(i + 1) % n]).0).fold(f32::INFINITY, f32::min)
}

/// Does `p` touch the shape: inside its fill (by its fill rule), or within `tolerance` of its
/// outline (plus half the stroke width when stroked)?
pub fn hit_test_shape(shape: &VShape, p: Pt, tolerance: f32) -> bool {
    let flats: Vec<Flat> = shape.paths.iter().map(|sp| flatten_sub(sp, FLATTEN_TOL * 4.0)).collect();
    if shape.fill.is_some_and(|c| c[3] > 0) {
        let rings: Vec<Vec<Pt>> = flats.iter().filter(|f| f.pts.len() >= 3).map(|f| f.pts.clone()).collect();
        let w = winding(&rings, p);
        if (shape.fill_rule == FillRule::NonZero && w != 0) || (shape.fill_rule == FillRule::EvenOdd && w % 2 != 0) {
            return true;
        }
    }
    let reach = tolerance.max(0.0) + valid_stroke(&shape.stroke).map_or(0.0, |s| s.1);
    flats.iter().any(|f| !f.pts.is_empty() && polyline_dist(f, p) <= reach)
}

/// Index of the topmost visible shape under `p` (see [`hit_test_shape`]).
pub fn hit_shape(layer: &VectorLayer, p: Pt, tolerance: f32) -> Option<usize> {
    if !finite(p) {
        return None;
    }
    (0..layer.shapes.len()).rev().find(|&i| layer.shapes[i].visible && hit_test_shape(&layer.shapes[i], p, tolerance))
}

/// The closest anchor or handle within `tol` of `p`. Handles sitting on their anchor are
/// ignored, and an anchor wins a tie.
pub fn hit_node(shape: &VShape, p: Pt, tol: f32) -> Option<NodeHit> {
    let mut best: Option<(f32, NodeHit)> = None;
    for (pi, sp) in shape.paths.iter().enumerate() {
        for (ni, n) in sp.nodes.iter().enumerate() {
            let cands = [(n.pos, NodePart::Anchor), (n.handle_in, NodePart::HandleIn), (n.handle_out, NodePart::HandleOut)];
            for (q, part) in cands {
                if part != NodePart::Anchor && q == n.pos {
                    continue;
                }
                let d = dist(p, q);
                if d <= tol && best.is_none_or(|(bd, _)| d < bd) {
                    best = Some((d, NodeHit { path: pi, node: ni, part }));
                }
            }
        }
    }
    best.map(|b| b.1)
}

/// The segment passing within `tol` of `p`, nearest first: (subpath, segment, t). `t` is the
/// cubic's parameter, or the linear fraction along a straight (corner-to-corner) segment; either
/// way `insert_node` with it puts the node at the nearest point.
pub fn nearest_segment(shape: &VShape, p: Pt, tol: f32) -> Option<(usize, usize, f32)> {
    let mut best: Option<(f32, usize, usize, f32)> = None;
    for (pi, sp) in shape.paths.iter().enumerate() {
        for si in 0..sp.segment_count() {
            let c = seg_pts(sp, si);
            let mut prev = (c[0], 0.0f32);
            let mut cand = (f32::INFINITY, 0.0f32);
            flatten_cubic(c, FLATTEN_TOL, &mut |q, t| {
                let (d, u) = seg_dist(p, prev.0, q);
                if d < cand.0 {
                    cand = (d, prev.1 + (t - prev.1) * u);
                }
                prev = (q, t);
            });
            // Polish t with a few Newton steps on (B(t) - p)·B'(t). Straight segments keep the
            // linear fraction, which is what `insert_node` uses for them.
            let mut t = cand.1;
            for _ in 0..if is_line(&c) { 0 } else { 4 } {
                let (b, d1) = (eval(&c, t), deriv(&c, t));
                let e = 1e-3;
                let d2 = mul(sub(deriv(&c, (t + e).min(1.0)), deriv(&c, (t - e).max(0.0))), 0.5 / e);
                let f = dot(sub(b, p), d1);
                let fp = dot(d1, d1) + dot(sub(b, p), d2);
                if fp.abs() < 1e-9 {
                    break;
                }
                let nt = (t - f / fp).clamp(0.0, 1.0);
                if dist(eval(&c, nt), p) > dist(eval(&c, t), p) {
                    break;
                }
                t = nt;
            }
            let d = dist(eval(&c, t), p).min(cand.0);
            if d <= tol && best.is_none_or(|b| d < b.0) {
                best = Some((d, pi, si, t));
            }
        }
    }
    best.map(|b| (b.1, b.2, b.3))
}

/// Split segment `seg` of subpath `path` at curve parameter `t` (0..1) without changing the
/// curve (a straight segment gets a corner node at fraction `t` along it). Returns the new node's index, or `None` for bad indices or `t`.
pub fn insert_node(shape: &mut VShape, path: usize, seg: usize, t: f32) -> Option<usize> {
    let sp = shape.paths.get_mut(path)?;
    if seg >= sp.segment_count() || !t.is_finite() {
        return None;
    }
    let t = t.clamp(0.0, 1.0);
    let n = sp.nodes.len();
    let j = (seg + 1) % n;
    let c = seg_pts(sp, seg);
    let node = if is_line(&c) {
        Node::corner(lerp(c[0], c[3], t))
    } else {
        let (l, r) = split(c, t);
        sp.nodes[seg].handle_out = l[1];
        sp.nodes[j].handle_in = r[2];
        Node { pos: l[3], handle_in: l[2], handle_out: r[1] }
    };
    sp.nodes.insert(seg + 1, node);
    Some(seg + 1)
}

/// Remove a node (its neighbours keep their handles). A subpath left with no nodes is removed.
/// Returns false for bad indices.
pub fn delete_node(shape: &mut VShape, path: usize, node: usize) -> bool {
    let Some(sp) = shape.paths.get_mut(path) else { return false };
    if node >= sp.nodes.len() {
        return false;
    }
    sp.nodes.remove(node);
    if sp.nodes.is_empty() {
        shape.paths.remove(path);
    }
    true
}

// ---------------------------------------------------------------------------------------------
// SVG export
// ---------------------------------------------------------------------------------------------

fn num(v: f32) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" || s.is_empty() { "0".into() } else { s.into() }
}
fn pt(p: Pt) -> String {
    format!("{} {}", num(p.0), num(p.1))
}
fn hex(c: [u8; 4]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// SVG path data for subpaths (M, L, C, Z; absolute).
pub fn path_data(paths: &[SubPath]) -> String {
    let mut d = String::new();
    for sp in paths {
        let Some(first) = sp.nodes.first() else { continue };
        if !d.is_empty() {
            d.push(' ');
        }
        d += &format!("M{}", pt(first.pos));
        for i in 0..sp.segment_count() {
            let c = seg_pts(sp, i);
            let closing = sp.closed && i + 1 == sp.nodes.len();
            if is_line(&c) {
                if !closing {
                    d += &format!(" L{}", pt(c[3]));
                }
            } else {
                d += &format!(" C{} {} {}", pt(c[1]), pt(c[2]), pt(c[3]));
            }
        }
        if sp.closed {
            d += " Z";
        }
    }
    d
}

/// A standalone SVG document with one `<path>` per shape (name kept as its `<title>`).
pub fn to_svg(layer: &VectorLayer, w: u32, h: u32) -> String {
    let mut s = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\">\n");
    for sh in &layer.shapes {
        s += &format!("  <path d=\"{}\"", path_data(&sh.paths));
        match sh.fill {
            Some(c) => {
                s += &format!(" fill=\"{}\"", hex(c));
                if c[3] < 255 {
                    s += &format!(" fill-opacity=\"{}\"", num(c[3] as f32 / 255.0));
                }
            }
            None => s += " fill=\"none\"",
        }
        if sh.fill_rule == FillRule::EvenOdd {
            s += " fill-rule=\"evenodd\"";
        }
        if let Some(st) = &sh.stroke {
            s += &format!(" stroke=\"{}\" stroke-width=\"{}\"", hex(st.color), num(st.width));
            if st.color[3] < 255 {
                s += &format!(" stroke-opacity=\"{}\"", num(st.color[3] as f32 / 255.0));
            }
            let cap = match st.cap {
                LineCap::Butt => "butt",
                LineCap::Round => "round",
                LineCap::Square => "square",
            };
            let join = match st.join {
                LineJoin::Miter => "miter",
                LineJoin::Round => "round",
                LineJoin::Bevel => "bevel",
            };
            s += &format!(" stroke-linecap=\"{cap}\" stroke-linejoin=\"{join}\" stroke-miterlimit=\"4\"");
        }
        if sh.opacity < 1.0 {
            s += &format!(" opacity=\"{}\"", num(sh.opacity));
        }
        if !sh.visible {
            s += " display=\"none\"";
        }
        if sh.name.is_empty() {
            s += "/>\n";
        } else {
            s += &format!("><title>{}</title></path>\n", xml_escape(&sh.name));
        }
    }
    s += "</svg>\n";
    s
}

// ---------------------------------------------------------------------------------------------
// SVG path data parsing
// ---------------------------------------------------------------------------------------------

struct Lexer<'a> {
    s: &'a [u8],
    i: usize,
}

impl Lexer<'_> {
    fn skip(&mut self) {
        while self.i < self.s.len() && (self.s[self.i].is_ascii_whitespace() || self.s[self.i] == b',') {
            self.i += 1;
        }
    }
    fn at_number(&mut self) -> bool {
        self.skip();
        self.i < self.s.len() && matches!(self.s[self.i], b'0'..=b'9' | b'.' | b'-' | b'+')
    }
    fn number(&mut self) -> Result<f32, String> {
        self.skip();
        let s = self.s;
        let start = self.i;
        let mut i = self.i;
        if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
            i += 1;
        }
        let mut digits = 0;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
        if i < s.len() && s[i] == b'.' {
            i += 1;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
                digits += 1;
            }
        }
        if digits == 0 {
            return Err(format!("expected a number at byte {start}"));
        }
        if i < s.len() && (s[i] == b'e' || s[i] == b'E') {
            let mut j = i + 1;
            if j < s.len() && (s[j] == b'+' || s[j] == b'-') {
                j += 1;
            }
            if j < s.len() && s[j].is_ascii_digit() {
                while j < s.len() && s[j].is_ascii_digit() {
                    j += 1;
                }
                i = j;
            }
        }
        self.i = i;
        let v: f32 = std::str::from_utf8(&s[start..i]).ok().and_then(|t| t.parse().ok()).ok_or_else(|| format!("bad number at byte {start}"))?;
        if v.is_finite() { Ok(v) } else { Err(format!("number out of range at byte {start}")) }
    }
    fn flag(&mut self) -> Result<bool, String> {
        self.skip();
        match self.s.get(self.i) {
            Some(b'0') => {
                self.i += 1;
                Ok(false)
            }
            Some(b'1') => {
                self.i += 1;
                Ok(true)
            }
            _ => Err(format!("expected an arc flag at byte {}", self.i)),
        }
    }
    fn point(&mut self) -> Result<Pt, String> {
        Ok((self.number()?, self.number()?))
    }
}

#[derive(Default)]
struct PathBuilder {
    paths: Vec<SubPath>,
    cur: Vec<Node>,
    open: bool,
    start: Pt,
    pos: Pt,
}

impl PathBuilder {
    fn finish(&mut self, closed: bool) {
        let mut nodes = std::mem::take(&mut self.cur);
        if closed && nodes.len() > 1 && dist(nodes[0].pos, nodes[nodes.len() - 1].pos) < 1e-4 {
            let last = nodes.pop().unwrap();
            nodes[0].handle_in = last.handle_in;
        }
        if !nodes.is_empty() && (nodes.len() > 1 || closed) {
            self.paths.push(SubPath { nodes, closed });
        }
        self.open = false;
    }
    fn move_to(&mut self, p: Pt) {
        if self.open {
            self.finish(false);
        }
        self.cur = vec![Node::corner(p)];
        self.open = true;
        self.start = p;
        self.pos = p;
    }
    fn ensure(&mut self) {
        if !self.open {
            let s = self.start;
            self.cur = vec![Node::corner(s)];
            self.open = true;
            self.pos = s;
        }
    }
    fn line_to(&mut self, p: Pt) {
        self.ensure();
        self.cur.push(Node::corner(p));
        self.pos = p;
    }
    fn cubic_to(&mut self, c1: Pt, c2: Pt, p: Pt) {
        self.ensure();
        self.cur.last_mut().unwrap().handle_out = c1;
        self.cur.push(Node { pos: p, handle_in: c2, handle_out: p });
        self.pos = p;
    }
    fn close(&mut self) {
        if self.open {
            self.finish(true);
        }
        self.pos = self.start;
    }
    fn arc_to(&mut self, r: Pt, phi_deg: f32, large: bool, sweep: bool, p: Pt) {
        let p0 = self.pos;
        if dist(p0, p) < 1e-9 {
            return;
        }
        let (mut rx, mut ry) = (r.0.abs() as f64, r.1.abs() as f64);
        if rx < 1e-9 || ry < 1e-9 {
            self.line_to(p);
            return;
        }
        let phi = (phi_deg as f64).to_radians();
        let (sn, cs) = phi.sin_cos();
        let (dx, dy) = ((p0.0 - p.0) as f64 / 2.0, (p0.1 - p.1) as f64 / 2.0);
        let (x1, y1) = (cs * dx + sn * dy, -sn * dx + cs * dy);
        let lam = x1 * x1 / (rx * rx) + y1 * y1 / (ry * ry);
        if lam > 1.0 {
            rx *= lam.sqrt();
            ry *= lam.sqrt();
        }
        let num = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
        let den = rx * rx * y1 * y1 + ry * ry * x1 * x1;
        let mut coef = if den > 0.0 { (num / den).max(0.0).sqrt() } else { 0.0 };
        if large == sweep {
            coef = -coef;
        }
        let (cxp, cyp) = (coef * rx * y1 / ry, -coef * ry * x1 / rx);
        let cx = cs * cxp - sn * cyp + (p0.0 + p.0) as f64 / 2.0;
        let cy = sn * cxp + cs * cyp + (p0.1 + p.1) as f64 / 2.0;
        let ang = |ux: f64, uy: f64, vx: f64, vy: f64| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
        let (ux, uy) = ((x1 - cxp) / rx, (y1 - cyp) / ry);
        let (vx, vy) = ((-x1 - cxp) / rx, (-y1 - cyp) / ry);
        let th1 = ang(1.0, 0.0, ux, uy);
        let mut dth = ang(ux, uy, vx, vy);
        if !sweep && dth > 0.0 {
            dth -= std::f64::consts::TAU;
        } else if sweep && dth < 0.0 {
            dth += std::f64::consts::TAU;
        }
        if !dth.is_finite() || !cx.is_finite() || !cy.is_finite() {
            self.line_to(p);
            return;
        }
        let n = ((dth.abs() / std::f64::consts::FRAC_PI_2).ceil() as usize).clamp(1, 4);
        let d = dth / n as f64;
        let k = 4.0 / 3.0 * (d / 4.0).tan();
        let map = |x: f64, y: f64| ((cx + rx * cs * x - ry * sn * y) as f32, (cy + rx * sn * x + ry * cs * y) as f32);
        for i in 0..n {
            let (t1, t2) = (th1 + d * i as f64, th1 + d * (i + 1) as f64);
            let (s1, c1) = t1.sin_cos();
            let (s2, c2) = t2.sin_cos();
            let a = map(c1 - k * s1, s1 + k * c1);
            let b = map(c2 + k * s2, s2 - k * c2);
            let e = if i + 1 == n { p } else { map(c2, s2) };
            self.cubic_to(a, b, e);
        }
    }
}

/// Parse as much as is valid; the error (if any) says where it stopped.
fn parse_path_partial(d: &str) -> (Vec<SubPath>, Option<String>) {
    let mut lx = Lexer { s: d.as_bytes(), i: 0 };
    let mut b = PathBuilder::default();
    // Last cubic's second control point / last quadratic control point, for S and T.
    let mut last_c: Option<Pt> = None;
    let mut last_q: Option<Pt> = None;
    let mut err = None;
    'outer: loop {
        lx.skip();
        let Some(&c) = lx.s.get(lx.i) else { break };
        if !c.is_ascii_alphabetic() {
            err = Some(format!("expected a command at byte {}", lx.i));
            break;
        }
        lx.i += 1;
        if c == b'Z' || c == b'z' {
            b.close();
            last_c = None;
            last_q = None;
            continue;
        }
        let mut first = true;
        loop {
            let cmd = match (first, c) {
                (false, b'M') => b'L',
                (false, b'm') => b'l',
                _ => c,
            };
            let rel = cmd.is_ascii_lowercase();
            let o = if rel { b.pos } else { (0.0, 0.0) };
            let r = |p: Pt| add(p, o);
            let res: Result<(), String> = (|| {
                let (mut nc, mut nq) = (None, None);
                match cmd.to_ascii_uppercase() {
                    b'M' => {
                        let p = r(lx.point()?);
                        b.move_to(p);
                    }
                    b'L' => {
                        let p = r(lx.point()?);
                        b.line_to(p);
                    }
                    b'H' => {
                        let x = lx.number()? + o.0;
                        b.line_to((x, b.pos.1));
                    }
                    b'V' => {
                        let y = lx.number()? + o.1;
                        b.line_to((b.pos.0, y));
                    }
                    b'C' => {
                        let (c1, c2, p) = (r(lx.point()?), r(lx.point()?), r(lx.point()?));
                        b.cubic_to(c1, c2, p);
                        nc = Some(c2);
                    }
                    b'S' => {
                        let (c2, p) = (r(lx.point()?), r(lx.point()?));
                        let c1 = last_c.map_or(b.pos, |lc| sub(mul(b.pos, 2.0), lc));
                        b.cubic_to(c1, c2, p);
                        nc = Some(c2);
                    }
                    b'Q' | b'T' => {
                        let q = if cmd.eq_ignore_ascii_case(&b'Q') { r(lx.point()?) } else { last_q.map_or(b.pos, |lq| sub(mul(b.pos, 2.0), lq)) };
                        let p = r(lx.point()?);
                        let p0 = b.pos;
                        b.cubic_to(lerp(p0, q, 2.0 / 3.0), lerp(p, q, 2.0 / 3.0), p);
                        nq = Some(q);
                    }
                    b'A' => {
                        let (rx, ry, rot) = (lx.number()?, lx.number()?, lx.number()?);
                        let (large, sweep) = (lx.flag()?, lx.flag()?);
                        let p = r(lx.point()?);
                        b.arc_to((rx, ry), rot, large, sweep, p);
                    }
                    _ => return Err(format!("unknown command '{}'", cmd as char)),
                }
                last_c = nc;
                last_q = nq;
                Ok(())
            })();
            if let Err(e) = res {
                err = Some(e);
                break 'outer;
            }
            first = false;
            if !lx.at_number() {
                break;
            }
        }
    }
    if b.open {
        b.finish(false);
    }
    (b.paths, err)
}

/// Parse SVG path data (M L H V C S Q T A Z, absolute and relative; quadratics and arcs become
/// cubics).
pub fn parse_path_data(d: &str) -> Result<Vec<SubPath>, String> {
    match parse_path_partial(d) {
        (p, None) => Ok(p),
        (_, Some(e)) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------
// SVG import
// ---------------------------------------------------------------------------------------------

/// Affine map (a, b, c, d, e, f): x' = a x + c y + e, y' = b x + d y + f.
#[derive(Clone, Copy, Debug)]
struct Mat([f64; 6]);

impl Mat {
    const ID: Mat = Mat([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    /// `self` after `o` (o is applied first).
    fn mul(self, o: Mat) -> Mat {
        let [a, b, c, d, e, f] = self.0;
        let [a2, b2, c2, d2, e2, f2] = o.0;
        Mat([a * a2 + c * b2, b * a2 + d * b2, a * c2 + c * d2, b * c2 + d * d2, a * e2 + c * f2 + e, b * e2 + d * f2 + f])
    }
    fn apply(&self, p: Pt) -> Pt {
        let [a, b, c, d, e, f] = self.0;
        let (x, y) = (p.0 as f64, p.1 as f64);
        ((a * x + c * y + e) as f32, (b * x + d * y + f) as f32)
    }
    fn scale_factor(&self) -> f32 {
        (self.0[0] * self.0[3] - self.0[1] * self.0[2]).abs().sqrt() as f32
    }
}

fn numbers(s: &str) -> Vec<f32> {
    let mut lx = Lexer { s: s.as_bytes(), i: 0 };
    let mut v = Vec::new();
    while lx.at_number() {
        match lx.number() {
            Ok(n) => v.push(n),
            Err(_) => break,
        }
    }
    v
}

fn parse_transform(s: &str) -> Mat {
    let mut m = Mat::ID;
    let mut rest = s;
    while let Some(open) = rest.find('(') {
        let name = rest[..open].trim_matches(|c: char| c.is_whitespace() || c == ',');
        let Some(close) = rest[open..].find(')') else { break };
        let a: Vec<f64> = numbers(&rest[open + 1..open + close]).into_iter().map(|v| v as f64).collect();
        let g = |i: usize, d: f64| a.get(i).copied().unwrap_or(d);
        let t = match name {
            "matrix" if a.len() >= 6 => Mat([a[0], a[1], a[2], a[3], a[4], a[5]]),
            "translate" => Mat([1.0, 0.0, 0.0, 1.0, g(0, 0.0), g(1, 0.0)]),
            "scale" => {
                let sx = g(0, 1.0);
                Mat([sx, 0.0, 0.0, g(1, sx), 0.0, 0.0])
            }
            "rotate" => {
                let (sn, cs) = g(0, 0.0).to_radians().sin_cos();
                let (cx, cy) = (g(1, 0.0), g(2, 0.0));
                let r = Mat([cs, sn, -sn, cs, 0.0, 0.0]);
                Mat([1.0, 0.0, 0.0, 1.0, cx, cy]).mul(r).mul(Mat([1.0, 0.0, 0.0, 1.0, -cx, -cy]))
            }
            "skewX" => Mat([1.0, 0.0, g(0, 0.0).to_radians().tan(), 1.0, 0.0, 0.0]),
            "skewY" => Mat([1.0, g(0, 0.0).to_radians().tan(), 0.0, 1.0, 0.0, 0.0]),
            _ => Mat::ID,
        };
        m = m.mul(t);
        rest = &rest[open + close + 1..];
    }
    if m.0.iter().all(|v| v.is_finite()) { m } else { Mat::ID }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Paint {
    None,
    Color([u8; 4]),
    Current,
}

fn parse_color(s: &str) -> Option<Paint> {
    let s = s.trim().to_ascii_lowercase();
    let s = s.trim_end_matches("!important").trim();
    if s == "none" {
        return Some(Paint::None);
    }
    if s == "currentcolor" {
        return Some(Paint::Current);
    }
    if let Some(rest) = s.strip_prefix("url(") {
        // Gradients/patterns aren't supported: use the fallback colour, else grey.
        let fb = rest.split_once(')').map(|(_, f)| f.trim()).unwrap_or("");
        return Some(if fb.is_empty() { Paint::Color([128, 128, 128, 255]) } else { parse_color(fb).unwrap_or(Paint::Color([128, 128, 128, 255])) });
    }
    if let Some(h) = s.strip_prefix('#') {
        let d: Vec<u8> = h.chars().map(|c| c.to_digit(16).map(|v| v as u8)).collect::<Option<_>>()?;
        return Some(Paint::Color(match d.len() {
            3 => [d[0] * 17, d[1] * 17, d[2] * 17, 255],
            4 => [d[0] * 17, d[1] * 17, d[2] * 17, d[3] * 17],
            6 => [d[0] * 16 + d[1], d[2] * 16 + d[3], d[4] * 16 + d[5], 255],
            8 => [d[0] * 16 + d[1], d[2] * 16 + d[3], d[4] * 16 + d[5], d[6] * 16 + d[7]],
            _ => return None,
        }));
    }
    if let Some(inner) = s.strip_prefix("rgba(").or_else(|| s.strip_prefix("rgb(")) {
        let inner = inner.trim_end_matches(')');
        let parts: Vec<&str> = inner.split(|c: char| c == ',' || c == '/' || c.is_whitespace()).filter(|p| !p.is_empty()).collect();
        if parts.len() < 3 {
            return None;
        }
        let comp = |p: &str, max: f32| -> Option<f32> {
            if let Some(v) = p.strip_suffix('%') { v.trim().parse::<f32>().ok().map(|v| v / 100.0 * max) } else { p.parse::<f32>().ok() }
        };
        let mut c = [0u8, 0, 0, 255];
        for i in 0..3 {
            c[i] = comp(parts[i], 255.0)?.round().clamp(0.0, 255.0) as u8;
        }
        if let Some(a) = parts.get(3) {
            c[3] = (comp(a, 1.0)? * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        return Some(Paint::Color(c));
    }
    let named: [u8; 3] = match s {
        "black" => [0, 0, 0],
        "white" => [255, 255, 255],
        "red" => [255, 0, 0],
        "green" => [0, 128, 0],
        "lime" => [0, 255, 0],
        "blue" => [0, 0, 255],
        "yellow" => [255, 255, 0],
        "cyan" | "aqua" => [0, 255, 255],
        "magenta" | "fuchsia" => [255, 0, 255],
        "gray" | "grey" => [128, 128, 128],
        "silver" => [192, 192, 192],
        "maroon" => [128, 0, 0],
        "olive" => [128, 128, 0],
        "navy" => [0, 0, 128],
        "purple" => [128, 0, 128],
        "teal" => [0, 128, 128],
        "orange" => [255, 165, 0],
        "pink" => [255, 192, 203],
        "brown" => [165, 42, 42],
        "transparent" => return Some(Paint::Color([0, 0, 0, 0])),
        _ => return None,
    };
    Some(Paint::Color([named[0], named[1], named[2], 255]))
}

/// A length in px: unitless/px, or pt/pc/mm/cm/in at 96 dpi. `None` for percentages and junk.
fn parse_len(s: &str) -> Option<f32> {
    let s = s.trim();
    let mut lx = Lexer { s: s.as_bytes(), i: 0 };
    let v = lx.number().ok()?;
    let unit = s[lx.i..].trim();
    let k = match unit {
        "" | "px" => 1.0,
        "pt" => 96.0 / 72.0,
        "pc" => 16.0,
        "mm" => 96.0 / 25.4,
        "cm" => 96.0 / 2.54,
        "in" => 96.0,
        _ => return None,
    };
    Some(v * k).filter(|v| v.is_finite())
}

/// Inherited presentation state.
#[derive(Clone, Debug)]
struct Style {
    fill: Paint,
    fill_opacity: f32,
    fill_rule: FillRule,
    stroke: Paint,
    stroke_opacity: f32,
    width: f32,
    cap: LineCap,
    join: LineJoin,
    color: [u8; 4],
    /// Product of group opacities above (not inherited in SVG, but groups multiply in).
    opacity: f32,
    hidden: bool,
}

impl Default for Style {
    fn default() -> Self {
        Style {
            fill: Paint::Color([0, 0, 0, 255]),
            fill_opacity: 1.0,
            fill_rule: FillRule::NonZero,
            stroke: Paint::None,
            stroke_opacity: 1.0,
            width: 1.0,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            color: [0, 0, 0, 255],
            opacity: 1.0,
            hidden: false,
        }
    }
}

fn opacity_val(s: &str) -> Option<f32> {
    let s = s.trim();
    let v = if let Some(p) = s.strip_suffix('%') { p.trim().parse::<f32>().ok()? / 100.0 } else { s.parse::<f32>().ok()? };
    v.is_finite().then(|| v.clamp(0.0, 1.0))
}

/// The element's own style (style="" beats presentation attributes), applied over `parent`.
/// Also returns the element's own `opacity`.
fn element_style(n: roxmltree::Node, parent: &Style) -> (Style, f32) {
    let mut props: Vec<(String, String)> = Vec::new();
    for a in n.attributes() {
        props.push((a.name().to_string(), a.value().to_string()));
    }
    if let Some(st) = n.attribute("style") {
        for decl in st.split(';') {
            if let Some((k, v)) = decl.split_once(':') {
                props.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
    }
    let mut s = parent.clone();
    let mut own_opacity = 1.0;
    // `color` first so currentColor in the same element sees it.
    for (k, v) in props.iter().filter(|(k, _)| k == "color") {
        let _ = k;
        if let Some(Paint::Color(c)) = parse_color(v) {
            s.color = c;
        }
    }
    for (k, v) in &props {
        let v = v.as_str();
        match k.as_str() {
            "fill" => {
                if let Some(p) = parse_color(v) {
                    s.fill = p;
                }
            }
            "stroke" => {
                if let Some(p) = parse_color(v) {
                    s.stroke = p;
                }
            }
            "fill-opacity" => s.fill_opacity = opacity_val(v).unwrap_or(s.fill_opacity),
            "stroke-opacity" => s.stroke_opacity = opacity_val(v).unwrap_or(s.stroke_opacity),
            "opacity" => own_opacity = opacity_val(v).unwrap_or(1.0),
            "stroke-width" => {
                if let Some(w) = parse_len(v).filter(|w| *w >= 0.0) {
                    s.width = w;
                }
            }
            "fill-rule" => {
                s.fill_rule = match v.trim() {
                    "evenodd" => FillRule::EvenOdd,
                    "nonzero" => FillRule::NonZero,
                    _ => s.fill_rule,
                }
            }
            "stroke-linecap" => {
                s.cap = match v.trim() {
                    "round" => LineCap::Round,
                    "square" => LineCap::Square,
                    "butt" => LineCap::Butt,
                    _ => s.cap,
                }
            }
            "stroke-linejoin" => {
                s.join = match v.trim() {
                    "round" => LineJoin::Round,
                    "bevel" => LineJoin::Bevel,
                    "miter" | "miter-clip" | "arcs" => LineJoin::Miter,
                    _ => s.join,
                }
            }
            "display" if v.trim() == "none" => s.hidden = true,
            "visibility" if matches!(v.trim(), "hidden" | "collapse") => s.hidden = true,
            _ => {}
        }
    }
    (s, own_opacity)
}

fn len_attr(n: roxmltree::Node, name: &str) -> Option<f32> {
    n.attribute(name).and_then(parse_len)
}

fn element_paths(n: roxmltree::Node) -> Option<Vec<SubPath>> {
    let g = |k: &str| len_attr(n, k).unwrap_or(0.0);
    Some(match n.tag_name().name() {
        "path" => parse_path_partial(n.attribute("d")?).0,
        "rect" => {
            let (x, y, w, h) = (g("x"), g("y"), g("width"), g("height"));
            if w <= 0.0 || h <= 0.0 {
                return None;
            }
            let (mut rx, mut ry) = (len_attr(n, "rx"), len_attr(n, "ry"));
            if rx.is_none() {
                rx = ry;
            }
            if ry.is_none() {
                ry = rx;
            }
            let rx = rx.unwrap_or(0.0).clamp(0.0, w / 2.0);
            let ry = ry.unwrap_or(0.0).clamp(0.0, h / 2.0);
            vec![round_rect_path(x, y, x + w, y + h, rx, ry)]
        }
        "circle" => {
            let r = g("r");
            if r <= 0.0 {
                return None;
            }
            vec![ellipse_path((g("cx"), g("cy")), r, r)]
        }
        "ellipse" => {
            let (rx, ry) = (g("rx"), g("ry"));
            if rx <= 0.0 || ry <= 0.0 {
                return None;
            }
            vec![ellipse_path((g("cx"), g("cy")), rx, ry)]
        }
        "line" => vec![SubPath { nodes: vec![Node::corner((g("x1"), g("y1"))), Node::corner((g("x2"), g("y2")))], closed: false }],
        tag @ ("polyline" | "polygon") => {
            let v = numbers(n.attribute("points")?);
            let nodes: Vec<Node> = v.as_chunks::<2>().0.iter().map(|c| Node::corner((c[0], c[1]))).collect();
            if nodes.is_empty() {
                return None;
            }
            vec![SubPath { nodes, closed: tag == "polygon" }]
        }
        _ => return None,
    })
}

fn with_alpha(c: [u8; 4], k: f32) -> [u8; 4] {
    [c[0], c[1], c[2], (c[3] as f32 * k).round().clamp(0.0, 255.0) as u8]
}

fn walk(node: roxmltree::Node, parent: &Style, m: Mat, out: &mut Vec<VShape>, depth: u32) {
    if depth > 64 {
        return;
    }
    for child in node.children().filter(|c| c.is_element()) {
        let tag = child.tag_name().name();
        if matches!(
            tag,
            "defs" | "clipPath" | "mask" | "symbol" | "marker" | "pattern" | "linearGradient" | "radialGradient" | "filter" | "style" | "script" | "title" | "desc" | "metadata" | "text" | "image" | "use" | "foreignObject"
        ) {
            continue;
        }
        let (mut st, own_op) = element_style(child, parent);
        let m2 = m.mul(child.attribute("transform").map_or(Mat::ID, parse_transform));
        match tag {
            "g" | "a" | "switch" | "svg" => {
                st.opacity *= own_op;
                let m3 = if tag == "svg" {
                    m2.mul(Mat([1.0, 0.0, 0.0, 1.0, len_attr(child, "x").unwrap_or(0.0) as f64, len_attr(child, "y").unwrap_or(0.0) as f64]))
                } else {
                    m2
                };
                walk(child, &st, m3, out, depth + 1);
            }
            _ => {
                let Some(mut paths) = element_paths(child) else { continue };
                for sp in &mut paths {
                    for n in &mut sp.nodes {
                        n.pos = m2.apply(n.pos);
                        n.handle_in = m2.apply(n.handle_in);
                        n.handle_out = m2.apply(n.handle_out);
                    }
                }
                let paint = |p: Paint, k: f32| match p {
                    Paint::None => None,
                    Paint::Color(c) => Some(with_alpha(c, k)),
                    Paint::Current => Some(with_alpha(st.color, k)),
                };
                let fill = paint(st.fill, st.fill_opacity);
                let stroke = paint(st.stroke, st.stroke_opacity).map(|c| VStroke { color: c, width: st.width * m2.scale_factor(), cap: st.cap, join: st.join }).filter(|s| s.width > 0.0);
                let name = child
                    .children()
                    .find(|c| c.has_tag_name("title"))
                    .and_then(|t| t.text())
                    .map(|t| t.trim().to_string())
                    .or_else(|| child.attribute("id").map(str::to_string))
                    .unwrap_or_else(|| tag.to_string());
                out.push(VShape { name, paths, fill, fill_rule: st.fill_rule, stroke, opacity: (st.opacity * own_op).clamp(0.0, 1.0), visible: !st.hidden });
            }
        }
    }
}

/// Import an SVG: the shapes (in pixel space) and the picture size in px. The size comes from the
/// root's width/height (px or unitless; pt/pc/mm/cm/in at 96 dpi), else the viewBox size, else
/// 800×600; a viewBox is mapped into that size (xMidYMid meet, or stretched with
/// preserveAspectRatio="none"). Supports path, rect, circle, ellipse, line, polyline, polygon
/// and nested g/svg with transforms, fill/stroke attributes and style="", hex/rgb()/basic named
/// colours. Text, images, gradients (drawn grey or their fallback colour), `use`, clips and
/// masks are skipped. Never panics on bad input.
pub fn from_svg(text: &str) -> Result<(VectorLayer, (f32, f32)), String> {
    let opt = roxmltree::ParsingOptions { allow_dtd: true, nodes_limit: 5_000_000, ..Default::default() };
    let doc = roxmltree::Document::parse_with_options(text, opt).map_err(|e| format!("not valid XML: {e}"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Err("not an SVG document (root is not <svg>)".into());
    }
    let vb: Option<[f32; 4]> = root.attribute("viewBox").map(numbers).filter(|v| v.len() >= 4 && v[2] > 0.0 && v[3] > 0.0).map(|v| [v[0], v[1], v[2], v[3]]);
    let wa = len_attr(root, "width").filter(|v| *v > 0.0);
    let ha = len_attr(root, "height").filter(|v| *v > 0.0);
    let (w, h) = match (wa, ha, vb) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some(v)) => (w, w * v[3] / v[2]),
        (None, Some(h), Some(v)) => (h * v[2] / v[3], h),
        (None, None, Some(v)) => (v[2], v[3]),
        (Some(w), None, None) => (w, 600.0),
        (None, Some(h), None) => (800.0, h),
        (None, None, None) => (800.0, 600.0),
    };
    let base = match vb {
        Some([vx, vy, vw, vh]) => {
            let (sx, sy) = ((w / vw) as f64, (h / vh) as f64);
            if root.attribute("preserveAspectRatio").is_some_and(|p| p.trim().starts_with("none")) {
                Mat([sx, 0.0, 0.0, sy, -vx as f64 * sx, -vy as f64 * sy])
            } else {
                let s = sx.min(sy);
                let tx = -vx as f64 * s + (w as f64 - vw as f64 * s) / 2.0;
                let ty = -vy as f64 * s + (h as f64 - vh as f64 * s) / 2.0;
                Mat([s, 0.0, 0.0, s, tx, ty])
            }
        }
        None => Mat::ID,
    };
    let (mut st, own) = element_style(root, &Style::default());
    st.opacity *= own;
    let m = base.mul(root.attribute("transform").map_or(Mat::ID, parse_transform));
    let mut shapes = Vec::new();
    walk(root, &st, m, &mut shapes, 0);
    Ok((VectorLayer { shapes }, (w, h)))
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod bool_tests {
    use super::*;

    fn square(x: f32, y: f32, s: f32) -> VShape {
        let mut v = VShape::from_polygon(&[(x, y), (x + s, y), (x + s, y + s), (x, y + s)], true);
        v.fill = Some([255, 0, 0, 255]);
        v
    }

    fn area(v: &VShape) -> f32 {
        // rendered coverage, in px
        let img = render(&VectorLayer { shapes: vec![v.clone()] }, 40, 40);
        img.pixels().map(|p| p.0[3] as f32 / 255.0).sum()
    }

    #[test]
    fn boolean_operations_on_two_overlapping_squares() {
        // 20×20 at (0,0) and at (10,10): overlap 10×10
        let (a, b) = (square(0.0, 0.0, 20.0), square(10.0, 10.0, 20.0));
        let s = [a, b];
        let check = |op, want: f32| {
            let got = area(&combine(&s, op).unwrap());
            assert!((got - want).abs() < 4.0, "{op:?}: {got} vs {want}");
        };
        check(BoolOp::Unite, 700.0);
        check(BoolOp::Subtract, 300.0);
        check(BoolOp::Intersect, 100.0);
        check(BoolOp::Exclude, 600.0);
        assert!(combine(&s[..1], BoolOp::Unite).is_none());
        assert_eq!(combine(&s, BoolOp::Unite).unwrap().fill, Some([255, 0, 0, 255]));
    }

    #[test]
    fn refitted_outlines_stay_close_to_the_originals() {
        // a big circle and a star, united: few nodes, and the outline still matches
        let mut c = VShape::new("c", vec![ellipse_path((400.0, 400.0), 300.0, 300.0)]);
        c.fill = Some([0, 0, 0, 255]);
        let mut st = VShape::from_kind(&crate::shapes::ShapeKind::Star { points: 5, inner: 0.45 }, (500.0, 100.0), (900.0, 500.0), 0.0, Some([0, 0, 0, 255]), None);
        st.fill = Some([0, 0, 0, 255]);
        let r = combine(&[c.clone(), st.clone()], BoolOp::Unite).unwrap();
        let nodes: usize = r.paths.iter().map(|p| p.nodes.len()).sum();
        assert!(nodes <= 40, "{nodes} nodes");
        // compare with the exact union at many points
        let (a, b) = (area_of(&c), area_of(&st));
        let exact = overlay(&a, &b, i_overlay::core::overlay_rule::OverlayRule::Union);
        let ring_pts: Vec<Pt> = exact.iter().flatten().map(|p| (p[0] as f32, p[1] as f32)).collect();
        for p in ring_pts.iter().step_by(7) {
            let d = r.paths.iter().map(|sp| polyline_dist(&flatten_sub(sp, 0.05), *p)).fold(f32::MAX, f32::min);
            assert!(d < 0.8, "point {p:?} is {d} px off");
        }
    }

    #[test]
    fn subtracting_a_circle_makes_a_hole() {
        let a = square(0.0, 0.0, 40.0);
        let mut c = VShape::new("c", vec![ellipse_path((20.0, 20.0), 10.0, 10.0)]);
        c.fill = Some([0, 0, 0, 255]);
        let r = combine(&[a, c], BoolOp::Subtract).unwrap();
        assert_eq!(r.paths.len(), 2);
        // refitted: the square keeps 4 corners, the round hole is a handful of curves
        let counts: Vec<usize> = r.paths.iter().map(|p| p.nodes.len()).collect();
        assert!(counts.iter().any(|&c| c == 4), "{counts:?}");
        assert!(counts.iter().all(|&c| c <= 12), "{counts:?}");
        let want = 1600.0 - std::f32::consts::PI * 100.0;
        assert!((area(&r) - want).abs() < 6.0, "{}", area(&r));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    const RED: [u8; 4] = [255, 0, 0, 255];

    fn area(img: &RgbaImage) -> f32 {
        img.pixels().map(|p| p.0[3] as f32 / 255.0).sum()
    }
    fn a(img: &RgbaImage, x: u32, y: u32) -> u8 {
        img.get_pixel(x, y).0[3]
    }
    fn filled(paths: Vec<SubPath>, rule: FillRule) -> VShape {
        VShape { fill: Some(RED), fill_rule: rule, ..VShape::new("t", paths) }
    }
    fn one(shape: VShape, w: u32, h: u32) -> RgbaImage {
        render(&VectorLayer { shapes: vec![shape] }, w, h)
    }
    /// Largest difference of premultiplied channels (colour under ~0 alpha doesn't count).
    fn max_diff(x: &RgbaImage, y: &RgbaImage) -> u8 {
        let pm = |p: &image::Rgba<u8>| [0, 1, 2].map(|i| (p.0[i] as u32 * p.0[3] as u32 / 255) as u8).into_iter().chain([p.0[3]]);
        x.pixels().zip(y.pixels()).flat_map(|(p, q)| pm(p).zip(pm(q)).map(|(a, b)| a.abs_diff(b))).max().unwrap_or(0)
    }
    fn reversed(mut sp: SubPath) -> SubPath {
        sp.nodes.reverse();
        for n in &mut sp.nodes {
            std::mem::swap(&mut n.handle_in, &mut n.handle_out);
        }
        sp
    }

    #[test]
    fn rectangle_fill_is_exact() {
        let img = one(VShape::from_polygon(&[(10.0, 10.0), (30.0, 10.0), (30.0, 20.0), (10.0, 20.0)], true), 40, 30);
        for (x, y, p) in img.enumerate_pixels() {
            let inside = (10..30).contains(&x) && (10..20).contains(&y);
            assert_eq!(p.0, if inside { [0, 0, 0, 255] } else { [0; 4] }, "{x},{y}");
        }
        // Fractional: area exact, half-covered column.
        let img = one(filled(vec![round_rect_path(10.5, 5.25, 40.75, 30.0, 0.0, 0.0)], FillRule::NonZero), 50, 40);
        let want = 30.25 * 24.75;
        assert!((area(&img) - want).abs() < 0.5, "{} vs {want}", area(&img));
        assert!(a(&img, 10, 20).abs_diff(128) <= 1);
    }

    #[test]
    fn shapes_partly_off_canvas_fill_correctly() {
        // Left and top beyond the canvas: edges outside must still count.
        let img = one(filled(vec![round_rect_path(-50.0, -20.0, 10.0, 10.0, 0.0, 0.0)], FillRule::NonZero), 20, 20);
        for (x, y, p) in img.enumerate_pixels() {
            assert_eq!(p.0[3], if x < 10 && y < 10 { 255 } else { 0 }, "{x},{y}");
        }
        let img = one(filled(vec![ellipse_path((0.0, 10.0), 30.0, 30.0)], FillRule::NonZero), 20, 20);
        assert_eq!(a(&img, 0, 10), 255);
        assert_eq!(a(&img, 19, 10), 255);
        let mut r = render_region(&VectorLayer { shapes: vec![filled(vec![ellipse_path((50.0, 50.0), 30.0, 20.0)], FillRule::NonZero)] }, Rect::new(30, 40, 50, 30));
        let full = render(&VectorLayer { shapes: vec![filled(vec![ellipse_path((50.0, 50.0), 30.0, 20.0)], FillRule::NonZero)] }, 100, 100);
        let crop = crate::document::crop_image(&full, Rect::new(30, 40, 50, 30));
        assert_eq!(max_diff(&r, &crop), 0);
        r.fill(0);
    }

    #[test]
    fn circle_area_within_one_percent() {
        let img = one(filled(vec![ellipse_path((60.0, 60.0), 50.0, 50.0)], FillRule::NonZero), 120, 120);
        let want = PI * 2500.0;
        assert!((area(&img) - want).abs() < want * 0.01, "{} vs {want}", area(&img));
        // κ cubic circle is within 0.03 % of the radius: a big one has nearly exact area too.
        let img = one(filled(vec![ellipse_path((500.0, 500.0), 450.0, 450.0)], FillRule::NonZero), 1000, 1000);
        let want = PI * 450.0 * 450.0;
        assert!((area(&img) - want).abs() < want * 0.001, "{} vs {want}", area(&img));
    }

    #[test]
    fn evenodd_donut_has_a_hole_and_nonzero_rules() {
        let outer = ellipse_path((50.0, 50.0), 40.0, 40.0);
        let inner = ellipse_path((50.0, 50.0), 20.0, 20.0);
        let img = one(filled(vec![outer.clone(), inner.clone()], FillRule::EvenOdd), 100, 100);
        assert_eq!(a(&img, 50, 50), 0, "hole");
        assert_eq!(a(&img, 50, 20), 255, "ring");
        let want = PI * (1600.0 - 400.0);
        assert!((area(&img) - want).abs() < want * 0.01);
        // Non-zero, same direction: solid, no seam along the inner circle.
        let img = one(filled(vec![outer.clone(), inner.clone()], FillRule::NonZero), 100, 100);
        assert_eq!(a(&img, 50, 50), 255);
        for i in 0..100 {
            let t = TAU * i as f32 / 100.0;
            let (x, y) = (50.0 + 20.0 * t.cos(), 50.0 + 20.0 * t.sin());
            assert_eq!(a(&img, x as u32, y as u32), 255, "seam at {x},{y}");
        }
        // Non-zero, opposite direction: hole.
        let img = one(filled(vec![outer, reversed(inner)], FillRule::NonZero), 100, 100);
        assert_eq!(a(&img, 50, 50), 0);
        assert!((area(&img) - want).abs() < want * 0.01);
    }

    fn line_shape(a: Pt, b: Pt, w: f32, cap: LineCap) -> VShape {
        let mut s = VShape::from_polygon(&[a, b], false);
        s.fill = None;
        s.stroke = Some(VStroke { color: RED, width: w, cap, join: LineJoin::Miter });
        s
    }

    #[test]
    fn stroke_width_on_a_horizontal_line() {
        let img = one(line_shape((10.0, 20.0), (50.0, 20.0), 6.0, LineCap::Butt), 60, 40);
        for x in 10..50 {
            let col: Vec<u8> = (14..26).map(|y| a(&img, x, y)).collect();
            assert_eq!(col, [0, 0, 0, 255, 255, 255, 255, 255, 255, 0, 0, 0], "x={x}");
        }
        assert_eq!(a(&img, 9, 20), 0, "butt end");
        assert!((area(&img) - 240.0).abs() < 0.5);
        // Odd width centred on a pixel-centre line gives half-covered edges.
        let img = one(line_shape((10.0, 20.5), (50.0, 20.5), 2.0, LineCap::Butt), 60, 40);
        assert_eq!((a(&img, 30, 19), a(&img, 30, 20), a(&img, 30, 21)), (128, 255, 128));
    }

    #[test]
    fn caps_differ_at_the_ends() {
        let butt = one(line_shape((20.0, 20.0), (50.0, 20.0), 10.0, LineCap::Butt), 80, 40);
        let round = one(line_shape((20.0, 20.0), (50.0, 20.0), 10.0, LineCap::Round), 80, 40);
        let square = one(line_shape((20.0, 20.0), (50.0, 20.0), 10.0, LineCap::Square), 80, 40);
        assert_eq!(a(&butt, 17, 20), 0);
        assert_eq!(a(&round, 17, 20), 255);
        assert_eq!(a(&round, 15, 15), 0, "round corner cut");
        assert_eq!(a(&square, 15, 15), 255, "square corner kept");
        let (ab, ar, asq) = (area(&butt), area(&round), area(&square));
        assert!((ab - 300.0).abs() < 0.5);
        assert!((ar - (300.0 + PI * 25.0)).abs() < 1.5, "{ar}");
        assert!((asq - 400.0).abs() < 0.5, "{asq}");
        // Joins: a right-angle polyline. Miter fills the outer corner, bevel and round don't.
        let mk = |join| {
            let mut s = VShape::from_polygon(&[(10.0, 30.0), (30.0, 30.0), (30.0, 10.0)], false);
            s.fill = None;
            s.stroke = Some(VStroke { color: RED, width: 8.0, cap: LineCap::Butt, join });
            one(s, 50, 50)
        };
        let (m, b, r) = (mk(LineJoin::Miter), mk(LineJoin::Bevel), mk(LineJoin::Round));
        assert_eq!(a(&m, 33, 33), 255);
        assert_eq!(a(&b, 33, 33), 0);
        assert!(a(&r, 31, 31) == 255 && a(&r, 33, 33) < 128);
        // Translucent stroke doesn't double-blend where pieces overlap.
        let mut s = VShape::from_polygon(&[(10.0, 30.0), (30.0, 30.0), (30.0, 10.0)], false);
        s.fill = None;
        s.stroke = Some(VStroke { color: [255, 0, 0, 128], width: 8.0, cap: LineCap::Round, join: LineJoin::Round });
        let img = one(s, 50, 50);
        assert!(img.pixels().all(|p| p.0[3] <= 128));
        assert_eq!(a(&img, 30, 30), 128);
    }

    #[test]
    fn fill_and_stroke_and_opacity() {
        let mut s = filled(vec![round_rect_path(10.0, 10.0, 30.0, 30.0, 0.0, 0.0)], FillRule::NonZero);
        s.stroke = Some(VStroke::new([0, 255, 0, 255], 2.0));
        let img = one(s.clone(), 40, 40);
        assert_eq!(img.get_pixel(20, 20).0, RED);
        assert_eq!(img.get_pixel(10, 20).0, [0, 255, 0, 255], "stroke over fill");
        assert_eq!(img.get_pixel(9, 20).0, [0, 255, 0, 255]);
        s.opacity = 0.5;
        let img = one(s.clone(), 40, 40);
        assert_eq!(img.get_pixel(10, 20).0, [0, 255, 0, 128], "fill doesn't show through the stroke");
        assert_eq!(img.get_pixel(20, 20).0, [255, 0, 0, 128]);
        s.visible = false;
        assert_eq!(area(&one(s, 40, 40)), 0.0);
        let b = VShape::from_kind(&ShapeKind::Rectangle, (10.0, 10.0), (30.0, 20.0), 0.0, Some(RED), Some(VStroke::new(RED, 4.0))).bounds().unwrap();
        assert_eq!(b, (8.0, 8.0, 32.0, 22.0));
    }

    #[test]
    fn from_kind_matches_shapes_draw() {
        let style = shapes::ShapeStyle { fill: Some(RED), stroke: Some(([0, 0, 255, 255], 3.0)) };
        let kinds = [
            ShapeKind::Rectangle,
            ShapeKind::RoundedRectangle { radius: 12.0 },
            ShapeKind::Ellipse,
            ShapeKind::Polygon { sides: 6 },
            ShapeKind::Star { points: 5, inner: 0.5 },
        ];
        for k in &kinds {
            for ang in [0.0, 30.0] {
                let mut want = RgbaImage::new(120, 100);
                shapes::draw(&mut want, k, (15.0, 12.0), (105.0, 88.0), ang, &style);
                let v = VShape::from_kind(k, (15.0, 12.0), (105.0, 88.0), ang, style.fill, Some(VStroke::new([0, 0, 255, 255], 3.0)));
                let got = one(v, 120, 100);
                let (aw, ag) = (area(&want), area(&got));
                assert!((aw - ag).abs() < aw * 0.01, "{k:?} {ang}: {ag} vs {aw}");
                let blue = |img: &RgbaImage| img.pixels().filter(|p| p.0[2] > 128).count() as f32;
                assert!((blue(&want) - blue(&got)).abs() < blue(&want) * 0.05, "{k:?} {ang} stroke: {} vs {}", blue(&got), blue(&want));
            }
        }
        for k in [ShapeKind::Line, ShapeKind::Arrow { head: 20.0 }] {
            let mut want = RgbaImage::new(100, 100);
            shapes::draw(&mut want, &k, (10.0, 50.0), (90.0, 50.0), 20.0, &shapes::ShapeStyle { fill: None, stroke: Some((RED, 4.0)) });
            let got = one(VShape::from_kind(&k, (10.0, 50.0), (90.0, 50.0), 20.0, None, Some(VStroke::new(RED, 4.0))), 100, 100);
            assert!(max_diff(&want, &got) <= 64 && (area(&want) - area(&got)).abs() < 2.0, "{k:?}: {} {} {}", max_diff(&want, &got), area(&want), area(&got));
        }
    }

    #[test]
    fn insert_node_keeps_the_picture() {
        let mut s = filled(vec![ellipse_path((60.0, 50.0), 45.0, 30.0)], FillRule::NonZero);
        s.stroke = Some(VStroke { color: [0, 0, 255, 255], width: 5.0, cap: LineCap::Round, join: LineJoin::Round });
        let before = one(s.clone(), 120, 100);
        let idx = insert_node(&mut s, 0, 1, 0.3).unwrap();
        assert_eq!(idx, 2);
        assert_eq!(s.paths[0].nodes.len(), 5);
        insert_node(&mut s, 0, 4, 0.5).unwrap(); // the closing segment
        assert_eq!(s.paths[0].nodes.len(), 6);
        let after = one(s.clone(), 120, 100);
        let d = max_diff(&before, &after);
        assert!(d <= 2, "max diff {d}");
        // A click on a straight edge inserts right there.
        for f in [0.25f32, 0.8] {
            let mut r = VShape::from_polygon(&[(0.0, 0.0), (40.0, 0.0), (40.0, 30.0)], true);
            let click = (40.0 * f, 0.6);
            let (pi, si, t) = nearest_segment(&r, click, 2.0).unwrap();
            let i = insert_node(&mut r, pi, si, t).unwrap();
            assert!(dist(r.paths[0].nodes[i].pos, (40.0 * f, 0.0)) < 0.1, "{f}: {:?}", r.paths[0].nodes[i].pos);
        }
        // Straight segment: a corner node on the line.
        let mut r = VShape::from_polygon(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)], true);
        assert_eq!(insert_node(&mut r, 0, 0, 0.5), Some(1));
        assert!(r.paths[0].nodes[1].is_corner() && r.paths[0].nodes[1].pos == (5.0, 0.0));
        assert!(insert_node(&mut r, 0, 9, 0.5).is_none() && insert_node(&mut r, 3, 0, 0.5).is_none() && insert_node(&mut r, 0, 0, f32::NAN).is_none());
        assert!(delete_node(&mut r, 0, 1));
        assert_eq!(r.paths[0].nodes.len(), 3);
        assert!(!delete_node(&mut r, 0, 7));
        for _ in 0..3 {
            assert!(delete_node(&mut r, 0, 0));
        }
        assert!(r.paths.is_empty());
    }

    #[test]
    fn hit_testing() {
        let mut ring = filled(vec![ellipse_path((50.0, 50.0), 40.0, 40.0), ellipse_path((50.0, 50.0), 20.0, 20.0)], FillRule::EvenOdd);
        ring.name = "ring".into();
        let mut line = line_shape((0.0, 90.0), (100.0, 90.0), 4.0, LineCap::Butt);
        line.name = "line".into();
        let layer = VectorLayer { shapes: vec![ring.clone(), line] };
        assert_eq!(hit_shape(&layer, (50.0, 20.0), 0.0), Some(0));
        assert_eq!(hit_shape(&layer, (50.0, 50.0), 0.0), None, "in the hole");
        assert_eq!(hit_shape(&layer, (50.0, 50.0), 21.0), Some(0), "near the inner outline");
        assert_eq!(hit_shape(&layer, (50.0, 88.5), 0.0), Some(1), "on the stroke");
        assert_eq!(hit_shape(&layer, (50.0, 85.0), 0.0), Some(0), "ring under the line");
        assert_eq!(hit_shape(&layer, (50.0, 95.0), 2.0), None);
        // Nodes and handles.
        let n0 = ring.paths[0].nodes[0];
        assert_eq!(hit_node(&ring, n0.pos, 3.0), Some(NodeHit { path: 0, node: 0, part: NodePart::Anchor }));
        assert_eq!(hit_node(&ring, (n0.handle_out.0 + 1.0, n0.handle_out.1), 3.0), Some(NodeHit { path: 0, node: 0, part: NodePart::HandleOut }));
        assert_eq!(hit_node(&ring, (n0.handle_in.0, n0.handle_in.1 + 1.0), 3.0), Some(NodeHit { path: 0, node: 0, part: NodePart::HandleIn }));
        assert_eq!(hit_node(&ring, (50.0, 50.0), 3.0), None);
        // Nearest segment returns the curve parameter: the point at 45° is t = 0.5 of seg 0.
        let p = (50.0 + 40.0 * (PI / 4.0).cos(), 50.0 + 40.0 * (PI / 4.0).sin());
        let (pi, si, t) = nearest_segment(&ring, (p.0 + 1.0, p.1 + 1.0), 3.0).unwrap();
        assert_eq!((pi, si), (0, 0));
        assert!((t - 0.5).abs() < 0.01, "{t}");
        let c = ring.paths[0].segment(si).unwrap();
        assert!(dist(eval(&c, t), p) < 0.1);
        assert!(nearest_segment(&ring, (50.0, 50.0), 3.0).is_none());
    }

    #[test]
    fn transform_moves_pixels() {
        let mut s = filled(vec![round_rect_path(10.0, 10.0, 20.0, 20.0, 0.0, 0.0)], FillRule::NonZero);
        let before = one(s.clone(), 60, 60);
        s.transform(|(x, y)| (x + 25.0, y + 17.0));
        let after = one(s.clone(), 60, 60);
        for y in 0..60 - 17 {
            for x in 0..60 - 25 {
                assert_eq!(before.get_pixel(x, y), after.get_pixel(x + 25, y + 17));
            }
        }
        s.transform(|(x, y)| (x * 2.0, y * 2.0));
        assert_eq!(s.bounds(), Some((70.0, 54.0, 90.0, 74.0)));
    }

    #[test]
    fn svg_round_trip() {
        let mut shapes = vec![
            VShape::from_kind(&ShapeKind::Star { points: 5, inner: 0.45 }, (10.0, 10.0), (90.0, 90.0), 12.0, Some([200, 30, 60, 255]), Some(VStroke { color: [0, 0, 0, 200], width: 3.5, cap: LineCap::Round, join: LineJoin::Bevel })),
            VShape { fill_rule: FillRule::EvenOdd, opacity: 0.6, ..filled(vec![ellipse_path((120.0, 60.0), 50.0, 40.0), ellipse_path((120.0, 60.0), 20.0, 20.0)], FillRule::EvenOdd) },
            line_shape((5.0, 110.0), (190.0, 95.0), 6.0, LineCap::Square),
            VShape::from_kind(&ShapeKind::RoundedRectangle { radius: 10.0 }, (100.0, 20.0), (180.0, 110.0), -20.0, Some([0, 120, 255, 100]), None),
        ];
        shapes[0].name = "Star <&> \"one\"".into();
        let layer = VectorLayer { shapes };
        let svg = to_svg(&layer, 200, 120);
        let (back, size) = from_svg(&svg).unwrap();
        assert_eq!(size, (200.0, 120.0));
        assert_eq!(back.shapes.len(), 4);
        assert_eq!(back.shapes[0].name, layer.shapes[0].name);
        for (x, y) in layer.shapes.iter().zip(&back.shapes) {
            assert_eq!((x.fill_rule, x.visible, x.paths.len()), (y.fill_rule, y.visible, y.paths.len()));
            assert_eq!(x.fill.map(|c| c[..3].to_vec()), y.fill.map(|c| c[..3].to_vec()));
            assert_eq!(x.stroke.as_ref().map(|s| (s.cap, s.join)), y.stroke.as_ref().map(|s| (s.cap, s.join)));
        }
        let (a0, a1) = (render(&layer, 200, 120), render(&back, 200, 120));
        let d = max_diff(&a0, &a1);
        assert!(d <= 3, "round trip differs by {d}");
    }

    #[test]
    fn svg_import_features() {
        let svg = r##"<?xml version="1.0"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" width="2in" height="1in" viewBox="0 0 20 10">
  <g transform="translate(10 0)" fill="blue" opacity="0.5">
    <rect x="1" y="1" width="4" height="4" style="fill: rgb(0, 255, 0); stroke:#f00; stroke-width:0.5"/>
    <circle cx="5" cy="5" r="2" id="dot"/>
  </g>
  <polygon points="0,0 4,0 4,4" fill="none" stroke="red"/>
  <polyline points="0 9 5 9 5 5" fill="none" stroke="currentColor" color="#0000ff80"/>
  <line x1="0" y1="0" x2="20" y2="10" stroke="black" transform="rotate(90 10 5)"/>
  <ellipse cx="3" cy="3" rx="2" ry="1" transform="matrix(2 0 0 2 0 0) scale(0.5)"/>
  <path d="M0 0h2v2z" style="display:none"/>
  <text>skip me</text>
</svg>"##;
        let (l, size) = from_svg(svg).unwrap();
        assert_eq!(size, (192.0, 96.0));
        assert_eq!(l.shapes.len(), 7);
        let r = &l.shapes[0];
        assert_eq!(r.fill, Some([0, 255, 0, 255]));
        assert_eq!(r.stroke.as_ref().unwrap().color, RED);
        assert!((r.stroke.as_ref().unwrap().width - 4.8).abs() < 1e-3, "stroke scales with the viewBox");
        assert!((r.opacity - 0.5).abs() < 1e-6);
        let (x0, y0, x1, y1) = r.path_bounds().unwrap();
        assert!((x0 - 105.6).abs() < 1e-3 && (y0 - 9.6).abs() < 1e-3 && (x1 - 144.0).abs() < 1e-3 && (y1 - 48.0).abs() < 1e-3);
        assert_eq!(l.shapes[1].name, "dot");
        assert_eq!(l.shapes[1].fill, Some([0, 0, 255, 255]));
        assert_eq!(l.shapes[2].fill, None);
        assert!(l.shapes[2].paths[0].closed && !l.shapes[3].paths[0].closed);
        assert_eq!(l.shapes[3].stroke.as_ref().unwrap().color, [0, 0, 255, 128]);
        let (ax, ay, bx, by) = l.shapes[4].path_bounds().unwrap();
        assert!((ax - 48.0).abs() < 1e-2 && (ay + 48.0).abs() < 1e-2 && (bx - 144.0).abs() < 1e-2 && (by - 144.0).abs() < 1e-2, "{:?}", l.shapes[4].path_bounds());
        let (ex0, _, ex1, _) = l.shapes[5].path_bounds().unwrap();
        assert!((ex0 - 9.6).abs() < 0.01 && (ex1 - 48.0).abs() < 0.01);
        assert!(!l.shapes[6].visible);
        // Size fallbacks.
        assert_eq!(from_svg(r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#).unwrap().1, (800.0, 600.0));
        assert_eq!(from_svg(r#"<svg viewBox="0 0 30 40"/>"#).unwrap().1, (30.0, 40.0));
        assert_eq!(from_svg(r#"<svg width="72pt" height="10mm"/>"#).unwrap().1.0, 96.0);
        assert!(from_svg("<html/>").is_err());
    }

    fn nodes_of(d: &str) -> Vec<SubPath> {
        parse_path_data(d).unwrap_or_else(|e| panic!("{d}: {e}"))
    }
    fn close(a: Pt, b: Pt) -> bool {
        dist(a, b) < 1e-3
    }

    #[test]
    fn path_data_commands() {
        // M with implicit L, H, V, Z, relative forms.
        let p = nodes_of("M10 10 20 10 V20 H10 Z m5,5 l2 0 v2 h-2 z");
        assert_eq!(p.len(), 2);
        assert!(p[0].closed && p[0].nodes.len() == 4 && p[0].nodes.iter().all(Node::is_corner));
        assert_eq!(p[0].nodes.iter().map(|n| n.pos).collect::<Vec<_>>(), [(10.0, 10.0), (20.0, 10.0), (20.0, 20.0), (10.0, 20.0)]);
        // After Z the current point is the subpath start (10,10), so m5,5 → (15,15).
        assert_eq!(p[1].nodes.iter().map(|n| n.pos).collect::<Vec<_>>(), [(15.0, 15.0), (17.0, 15.0), (17.0, 17.0), (15.0, 17.0)]);
        // C/c and S/s.
        let p = nodes_of("M0 0 C 0 10 10 10 10 0 S 20 -10 20 0 c0 5 5 5 5 0 s5 -5 5 0");
        let n = &p[0].nodes;
        assert_eq!(n.len(), 5);
        assert_eq!((n[0].handle_out, n[1].handle_in, n[1].pos), ((0.0, 10.0), (10.0, 10.0), (10.0, 0.0)));
        assert_eq!(n[1].handle_out, (10.0, -10.0), "S reflects the previous control");
        assert_eq!((n[2].handle_in, n[2].pos), ((20.0, -10.0), (20.0, 0.0)));
        assert_eq!((n[2].handle_out, n[3].handle_in, n[3].pos), ((20.0, 5.0), (25.0, 5.0), (25.0, 0.0)));
        assert_eq!((n[3].handle_out, n[4].handle_in, n[4].pos), ((25.0, -5.0), (30.0, -5.0), (30.0, 0.0)));
        // Q/q/T → cubic with 2/3 controls.
        let p = nodes_of("M0 0 Q 15 30 30 0 T 60 0 q15 30 30 0");
        let n = &p[0].nodes;
        assert!(close(n[0].handle_out, (10.0, 20.0)) && close(n[1].handle_in, (20.0, 20.0)));
        assert!(close(n[1].handle_out, (40.0, -20.0)) && close(n[2].handle_in, (50.0, -20.0)) && close(n[2].pos, (60.0, 0.0)));
        assert!(close(n[3].pos, (90.0, 0.0)) && close(n[2].handle_out, (70.0, 20.0)));
        // Arcs: half circle, relative, packed flags, too-small radius scaled up, zero radius = line.
        let p = nodes_of("M0 50 A50 50 0 0 1 100 50");
        let c: Vec<[Pt; 4]> = (0..p[0].segment_count()).map(|i| p[0].segment(i).unwrap()).collect();
        assert_eq!(c.len(), 2);
        for seg in &c {
            for k in 0..=10 {
                let q = eval(seg, k as f32 / 10.0);
                assert!((dist(q, (50.0, 50.0)) - 50.0).abs() < 0.05, "{q:?}");
                assert!(q.1 <= 50.001, "sweep=1 goes through the top (y-down)");
            }
        }
        let p = nodes_of("M0 50a50 50 0 0150 0");
        assert!(close(p[0].nodes.last().unwrap().pos, (50.0, 50.0)));
        let p = nodes_of("M0 0 A1 1 0 0 0 10 0");
        assert!(close(p[0].nodes.last().unwrap().pos, (10.0, 0.0)) && p[0].segment_count() == 2);
        let q = eval(&p[0].segment(0).unwrap(), 1.0);
        assert!((dist(q, (5.0, 0.0)) - 5.0).abs() < 0.05);
        let p = nodes_of("M0 0 A0 5 0 0 0 10 0");
        assert!(p[0].nodes[1].is_corner());
        let p = nodes_of("M0 0 a 20 10 30 1 0 30 20");
        assert!(close(p[0].nodes.last().unwrap().pos, (30.0, 20.0)));
        // Number packing.
        let p = nodes_of("M1.5.5L-2-3l1e1-1E0");
        assert_eq!(p[0].nodes.iter().map(|n| n.pos).collect::<Vec<_>>(), [(1.5, 0.5), (-2.0, -3.0), (8.0, -4.0)]);
        // Path data round trip.
        let p = nodes_of("M0 0 C 0 10 10 10 10 0 L 20 0 Z");
        assert_eq!(nodes_of(&path_data(&p)), p);
    }

    #[test]
    fn bad_input_does_not_panic() {
        for d in ["", "Z", "M", "M 1", "L 1 2", "M1 2 X 3", "M 0 0 A 1 1 0 2 0 3 3", "M1e99 1 L2 2", "M0 0 C 1", "M 0 0 z 5", "--", "M0,0,", "M NaN 0", "M0 0 A 1e-30 1e30 0 1 1 1 1"] {
            let _ = parse_path_data(d);
        }
        assert!(parse_path_data("M1 2 X 3").is_err());
        assert!(parse_path_data("M 0 0 L 10 0 Z").is_ok());
        for s in ["", "<svg", "<svg><path d='M0 0 L'/></svg>", "<svg width='-5' height='abc' viewBox='0 0 0 0'><rect width='1e40' height='nan'/><circle r='-1'/><g transform='rotate(' /></svg>", "<svg><polygon points='1'/><path/></svg>"] {
            let _ = from_svg(s);
        }
        let weird = VShape {
            paths: vec![
                SubPath { nodes: vec![Node::corner((f32::NAN, 0.0)), Node::corner((f32::INFINITY, 5.0)), Node::corner((3.0, 3.0))], closed: true },
                SubPath { nodes: vec![Node::corner((1e30, -1e30)), Node::smooth((5.0, 5.0), (1e20, 0.0))], closed: true },
                SubPath { nodes: vec![Node::corner((5.0, 5.0))], closed: false },
                SubPath { nodes: vec![], closed: true },
            ],
            stroke: Some(VStroke { color: RED, width: 1e9, cap: LineCap::Round, join: LineJoin::Round }),
            opacity: f32::NAN,
            ..VShape::default()
        };
        for (w, h) in [(0, 0), (1, 1), (20, 20)] {
            let _ = render(&VectorLayer { shapes: vec![weird.clone()] }, w, h);
        }
        let _ = weird.bounds();
        let _ = hit_shape(&VectorLayer { shapes: vec![weird.clone()] }, (3.0, 3.0), 2.0);
        let _ = nearest_segment(&weird, (3.0, 3.0), 2.0);
        let _ = to_svg(&VectorLayer { shapes: vec![weird.clone()] }, 10, 10);
        for k in [ShapeKind::Polygon { sides: 0 }, ShapeKind::Arrow { head: f32::NAN }, ShapeKind::Ellipse, ShapeKind::RoundedRectangle { radius: f32::INFINITY }] {
            let s = VShape::from_kind(&k, (5.0, 5.0), (5.0, 5.0), f32::NAN, Some(RED), Some(VStroke::new(RED, f32::NAN)));
            let _ = one(s, 10, 10);
            let s = VShape::from_kind(&k, (f32::NAN, 5.0), (5.0, 5.0), 0.0, Some(RED), None);
            let _ = one(s, 10, 10);
        }
    }

    /// `cargo test --release -p brightwork-core vector::tests::timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn timing() {
        let mut shapes = Vec::new();
        for i in 0..20 {
            let f = i as f32;
            let (p0, p1) = ((100.0 + f * 60.0, 80.0 + f * 40.0), (1400.0 + f * 75.0, 1500.0 + f * 70.0));
            let kind = match i % 5 {
                0 => ShapeKind::Ellipse,
                1 => ShapeKind::Star { points: 7, inner: 0.5 },
                2 => ShapeKind::RoundedRectangle { radius: 80.0 },
                3 => ShapeKind::Polygon { sides: 9 },
                _ => ShapeKind::Rectangle,
            };
            let mut s = VShape::from_kind(&kind, p0, p1, f * 7.0, Some([(i * 12) as u8, 100, 200, 180 + i as u8]), Some(VStroke { color: [0, 0, 0, 255], width: 12.0, cap: LineCap::Round, join: LineJoin::Round }));
            s.opacity = 0.9;
            shapes.push(s);
        }
        let layer = VectorLayer { shapes };
        let _ = render(&layer, 3000, 3000);
        let mut best = f64::INFINITY;
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let img = render(&layer, 3000, 3000);
            best = best.min(t.elapsed().as_secs_f64());
            assert!(area(&img) > 1e6);
        }
        println!("3000x3000, 20 large shapes (fill + 12 px round stroke): {:.1} ms", best * 1000.0);
    }
}
