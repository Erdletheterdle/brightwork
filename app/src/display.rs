//! What's on screen: the composite, split into GPU tiles (big photos exceed the GPU's texture limit),
//! plus half-size copies for zoomed-out views (the GPU renderer has no mipmaps, so without these a
//! zoomed-out photo shimmers). Only the changed rectangle is recomposited and re-uploaded.

use brightwork_core::{Document, Rect};
use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureOptions};
use image::RgbaImage;

const TILE: u32 = 2048;
const MAX_LEVELS: usize = 6;

struct Level {
    img: RgbaImage,
    tiles: Vec<Option<TextureHandle>>,
    cols: u32,
    rows: u32,
    /// Area not yet uploaded to the GPU (in this level's pixels).
    pending: Rect,
}

impl Level {
    fn new(img: RgbaImage) -> Self {
        let (w, h) = img.dimensions();
        let cols = w.div_ceil(TILE).max(1);
        let rows = h.div_ceil(TILE).max(1);
        Level { img, tiles: (0..cols * rows).map(|_| None).collect(), cols, rows, pending: Rect::new(0, 0, w, h) }
    }
}

pub struct Display {
    levels: Vec<Level>,
    /// Canvas size this display was built for.
    pub size: (u32, u32),
    /// Changed since last frame, in canvas pixels (needs recompositing).
    stale: Rect,
    full: bool,
}

fn options(level: usize) -> TextureOptions {
    // Crisp pixels when zoomed in on the full-size level; smooth otherwise.
    TextureOptions {
        magnification: if level == 0 { egui::TextureFilter::Nearest } else { egui::TextureFilter::Linear },
        minification: egui::TextureFilter::Linear,
        wrap_mode: egui::TextureWrapMode::ClampToEdge,
        mipmap_mode: None,
    }
}

fn half(src: &RgbaImage, area: Rect, dst: &mut RgbaImage) -> Rect {
    // the matching area one level down, rounded outward
    let (dw, dh) = dst.dimensions();
    let r = Rect::from_f32_clipped(area.x as f32 / 2.0, area.y as f32 / 2.0, area.right() as f32 / 2.0, area.bottom() as f32 / 2.0, dw, dh);
    let (sw, sh) = src.dimensions();
    for y in r.y..r.bottom() {
        for x in r.x..r.right() {
            let mut acc = [0u32; 4];
            let mut wsum = 0u32;
            for (sx, sy) in [(2 * x, 2 * y), (2 * x + 1, 2 * y), (2 * x, 2 * y + 1), (2 * x + 1, 2 * y + 1)] {
                if sx < sw && sy < sh {
                    let p = src.get_pixel(sx, sy).0;
                    let a = p[3] as u32;
                    for c in 0..3 {
                        acc[c] += p[c] as u32 * a;
                    }
                    acc[3] += a;
                    wsum += 1;
                }
            }
            let a = acc[3];
            let px = if a == 0 { [0, 0, 0, 0] } else { [(acc[0] / a) as u8, (acc[1] / a) as u8, (acc[2] / a) as u8, (a / wsum.max(1)) as u8] };
            dst.put_pixel(x, y, image::Rgba(px));
        }
    }
    r
}

impl Display {
    pub fn new(doc: &Document) -> Self {
        let mut d = Display { levels: vec![], size: (doc.width, doc.height), stale: Rect::default(), full: true };
        d.rebuild(doc);
        d
    }

    fn rebuild(&mut self, doc: &Document) {
        self.size = (doc.width, doc.height);
        let mut levels = vec![Level::new(doc.composite())];
        while levels.len() < MAX_LEVELS {
            let last = &levels.last().unwrap().img;
            if last.width() <= 512 && last.height() <= 512 {
                break;
            }
            let (w, h) = (last.width().div_ceil(2), last.height().div_ceil(2));
            let mut next = RgbaImage::new(w, h);
            half(last, Rect::new(0, 0, last.width(), last.height()), &mut next);
            levels.push(Level::new(next));
        }
        self.levels = levels;
        self.full = false;
        self.stale = Rect::default();
    }

    /// Something in `r` changed (canvas pixels).
    pub fn invalidate(&mut self, r: Rect) {
        self.stale = self.stale.union(&r);
    }

    /// Everything changed (or the canvas size did).
    pub fn invalidate_all(&mut self) {
        self.full = true;
    }

    /// Bring the composite up to date with the document. Cheap when nothing changed.
    pub fn sync(&mut self, doc: &Document) {
        if self.full || self.size != (doc.width, doc.height) {
            self.rebuild(doc);
            return;
        }
        let r = self.stale.intersect(&doc.bounds());
        self.stale = Rect::default();
        if r.is_empty() {
            return;
        }
        doc.composite_into(&mut self.levels[0].img, r);
        self.levels[0].pending = self.levels[0].pending.union(&r);
        let mut area = r;
        for i in 1..self.levels.len() {
            let (lo, hi) = self.levels.split_at_mut(i);
            area = half(&lo[i - 1].img, area, &mut hi[0].img);
            hi[0].pending = hi[0].pending.union(&area);
        }
    }

    /// The full-resolution composite (for colour picking, histogram, copy merged).
    pub fn composite(&self) -> &RgbaImage {
        &self.levels[0].img
    }

    /// Which level to show at a zoom (screen pixels per canvas pixel).
    fn level_for(&self, zoom: f32) -> usize {
        let mut l = 0;
        let mut scale = zoom;
        while l + 1 < self.levels.len() && scale < 0.5 {
            l += 1;
            scale *= 2.0;
        }
        l
    }

    /// Draw the canvas with its top-left corner at `origin`, `zoom` screen points per canvas pixel.
    pub fn paint(&mut self, ctx: &egui::Context, painter: &egui::Painter, origin: egui::Pos2, zoom: f32, ppp: f32) {
        let li = self.level_for(zoom * ppp);
        let factor = (1u32 << li) as f32;
        let clip = painter.clip_rect();
        let level = &mut self.levels[li];
        let pending = std::mem::take(&mut level.pending);
        for ty in 0..level.rows {
            for tx in 0..level.cols {
                let tile_rect = Rect::new(tx * TILE, ty * TILE, TILE, TILE).intersect(&Rect::new(0, 0, level.img.width(), level.img.height()));
                let screen = egui::Rect::from_min_size(
                    origin + egui::vec2(tile_rect.x as f32, tile_rect.y as f32) * factor * zoom,
                    egui::vec2(tile_rect.w as f32, tile_rect.h as f32) * factor * zoom,
                );
                let slot = &mut level.tiles[(ty * level.cols + tx) as usize];
                let touched = pending.intersect(&tile_rect);
                match slot {
                    None => {
                        if !screen.intersects(clip) {
                            // upload later, when it scrolls into view
                            level.pending = level.pending.union(&tile_rect);
                            continue;
                        }
                        let img = to_color_image(&level.img, tile_rect);
                        *slot = Some(ctx.load_texture(format!("canvas-{li}-{tx}-{ty}"), img, options(li)));
                    }
                    Some(tex) if !touched.is_empty() => {
                        let img = to_color_image(&level.img, touched);
                        tex.set_partial([(touched.x - tile_rect.x) as usize, (touched.y - tile_rect.y) as usize], img, options(li));
                    }
                    _ => {}
                }
                if let Some(tex) = slot {
                    if screen.intersects(clip) {
                        painter.image(tex.id(), screen, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                    }
                }
            }
        }
    }
}

fn to_color_image(img: &RgbaImage, r: Rect) -> ColorImage {
    let mut buf = Vec::with_capacity((r.w * r.h * 4) as usize);
    let w = img.width() as usize;
    for y in r.y as usize..r.bottom() as usize {
        let start = (y * w + r.x as usize) * 4;
        buf.extend_from_slice(&img.as_raw()[start..start + r.w as usize * 4]);
    }
    ColorImage::from_rgba_unmultiplied([r.w as usize, r.h as usize], &buf)
}
