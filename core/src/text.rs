//! Text: render a line or paragraph with any TrueType/OpenType font into a new transparent layer.

use ab_glyph::{Font, FontArc, Glyph, PxScale, ScaleFont};
use image::{Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A font that always exists (Ubuntu Light, bundled with the UI toolkit, under the Ubuntu Font Licence).
pub fn builtin_font() -> FontArc {
    FontArc::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT).expect("bundled font is valid")
}

/// Fonts installed on this computer: (display name, path), sorted by name.
pub fn system_fonts() -> Vec<(String, PathBuf)> {
    let mut dirs: Vec<PathBuf> = vec![];
    if cfg!(windows) {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        dirs.push(Path::new(&windir).join("Fonts"));
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(Path::new(&local).join("Microsoft\\Windows\\Fonts"));
        }
    } else if cfg!(target_os = "macos") {
        dirs.extend(["/System/Library/Fonts", "/System/Library/Fonts/Supplemental", "/Library/Fonts"].map(PathBuf::from));
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(Path::new(&home).join("Library/Fonts"));
        }
    } else if cfg!(target_os = "android") {
        dirs.push(PathBuf::from("/system/fonts"));
    } else {
        dirs.extend(["/usr/share/fonts", "/usr/local/share/fonts"].map(PathBuf::from));
    }
    let mut out = vec![];
    let mut stack = dirs;
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if matches!(p.extension().and_then(|x| x.to_str()).map(|x| x.to_ascii_lowercase()).as_deref(), Some("ttf" | "otf")) {
                let name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("?").replace(['_', '-'], " ");
                out.push((name, p));
            }
        }
    }
    out.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    out.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
    out
}

pub fn load_font(path: &Path) -> Result<FontArc, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("Couldn't read the font: {e}"))?;
    FontArc::try_from_vec(bytes).map_err(|_| "That font file can't be used.".to_string())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextStyle {
    /// Height of the font in pixels.
    pub size: f32,
    pub color: [u8; 4],
    /// Extra space between lines, as a multiple of the normal line height.
    pub line_spacing: f32,
    /// Extra space between letters, in pixels.
    pub letter_spacing: f32,
    pub align: Align,
}

impl Default for TextStyle {
    fn default() -> Self {
        TextStyle { size: 64.0, color: [0, 0, 0, 255], line_spacing: 1.0, letter_spacing: 0.0, align: Align::Left }
    }
}

/// Size in pixels the text will take up.
pub fn measure(font: &FontArc, text: &str, style: &TextStyle) -> (f32, f32) {
    let sf = font.as_scaled(PxScale::from(style.size.max(1.0)));
    let line_h = (sf.ascent() - sf.descent() + sf.line_gap()) * style.line_spacing.max(0.1);
    let widest = text.lines().map(|l| line_width(font, l, style)).fold(0.0f32, f32::max);
    let lines = text.split('\n').count().max(1) as f32;
    (widest, line_h * (lines - 1.0) + sf.ascent() - sf.descent())
}

fn line_width(font: &FontArc, line: &str, style: &TextStyle) -> f32 {
    let sf = font.as_scaled(PxScale::from(style.size.max(1.0)));
    let mut x = 0.0;
    let mut prev = None;
    for ch in line.chars() {
        let id = sf.glyph_id(ch);
        if let Some(p) = prev {
            x += sf.kern(p, id);
        }
        x += sf.h_advance(id) + style.letter_spacing;
        prev = Some(id);
    }
    (x - style.letter_spacing).max(0.0)
}

/// Draw text onto `img` with its top-left at (x, y) (anti-aliased, composited over what's there).
pub fn draw(img: &mut RgbaImage, font: &FontArc, text: &str, x: f32, y: f32, style: &TextStyle) {
    let sf = font.as_scaled(PxScale::from(style.size.max(1.0)));
    let line_h = (sf.ascent() - sf.descent() + sf.line_gap()) * style.line_spacing.max(0.1);
    let block_w = measure(font, text, style).0;
    let (w, h) = (img.width() as i64, img.height() as i64);
    for (row, line) in text.split('\n').enumerate() {
        let lw = line_width(font, line, style);
        let mut cx = x + match style.align {
            Align::Left => 0.0,
            Align::Center => (block_w - lw) / 2.0,
            Align::Right => block_w - lw,
        };
        let baseline = y + sf.ascent() + row as f32 * line_h;
        let mut prev = None;
        for ch in line.chars() {
            let id = sf.glyph_id(ch);
            if let Some(p) = prev {
                cx += sf.kern(p, id);
            }
            let glyph: Glyph = id.with_scale_and_position(sf.scale(), ab_glyph::point(cx, baseline));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let b = outlined.px_bounds();
                outlined.draw(|gx, gy, cov| {
                    let (px, py) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
                    if px < 0 || py < 0 || px >= w || py >= h || cov <= 0.0 {
                        return;
                    }
                    let under = img.get_pixel(px as u32, py as u32).0;
                    let out = crate::blend::composite_pixel(under, style.color, cov.min(1.0), crate::blend::BlendMode::Normal);
                    img.put_pixel(px as u32, py as u32, Rgba(out));
                });
            }
            cx += sf.h_advance(id) + style.letter_spacing;
            prev = Some(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_inside_the_measured_box() {
        let font = builtin_font();
        let style = TextStyle { size: 40.0, color: [255, 0, 0, 255], ..Default::default() };
        let (tw, th) = measure(&font, "Hello\nWorld", &style);
        assert!(tw > 60.0 && th > 70.0, "{tw} {th}");
        let mut img = RgbaImage::new(300, 200);
        draw(&mut img, &font, "Hello\nWorld", 10.0, 10.0, &style);
        let painted: Vec<(u32, u32)> = img.enumerate_pixels().filter(|p| p.2 .0[3] > 0).map(|p| (p.0, p.1)).collect();
        assert!(painted.len() > 300);
        assert!(painted.iter().all(|&(x, y)| x as f32 >= 9.0 && (x as f32) <= 12.0 + tw && y as f32 >= 9.0 && (y as f32) <= 12.0 + th));
        // off-canvas text must not panic
        draw(&mut img, &font, "edge", -50.0, 190.0, &style);
    }
}
