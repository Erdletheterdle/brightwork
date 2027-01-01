//! Opening and saving pictures, and Brightwork projects (`.bwork`: a zip of layer PNGs plus a JSON description).
//! Saving always writes a temporary file next to the target and renames it into place, so a crash or full
//! disk never leaves a half-written file where the old one was.

use crate::blend::BlendMode;
use crate::document::{check_size, Document, Layer};
use image::{DynamicImage, GrayImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const PROJECT_EXT: &str = "bwork";

/// What can be opened, for file dialogs.
pub const OPEN_EXTS: &[&str] =
    &["png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff", "gif", "ico", "tga", "qoi", "pnm", "ppm", "pgm", "exr", "hdr", "dds", "avif", "svg", PROJECT_EXT];
/// What can be exported.
pub const SAVE_EXTS: &[&str] = &["png", "jpg", "webp", "bmp", "tif", "gif", "tga", "ico", "qoi"];

#[derive(Debug)]
pub struct IoError(pub String);

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for IoError {}

fn err(context: &str, e: impl std::fmt::Display) -> IoError {
    IoError(format!("{context}: {e}"))
}

fn ext_of(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_image_width = Some(crate::document::MAX_SIDE);
    l.max_image_height = Some(crate::document::MAX_SIDE);
    l.max_alloc = Some(4 << 30);
    l
}

/// Decode a picture from memory (clipboard, drag and drop), honouring EXIF orientation.
pub fn decode_bytes(bytes: &[u8]) -> Result<RgbaImage, IoError> {
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().map_err(|e| err("Couldn't read it", e))?;
    reader.limits(limits());
    decode(reader)
}

fn decode<R: std::io::BufRead + Seek>(reader: ImageReader<R>) -> Result<RgbaImage, IoError> {
    if reader.format().is_none() {
        return Err(IoError("This isn't a picture format Brightwork can read.".into()));
    }
    let mut decoder = reader.into_decoder().map_err(|e| err("Couldn't read this picture", e))?;
    let (w, h) = decoder.dimensions();
    check_size(w, h).map_err(|e| IoError(e.to_string()))?;
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| err("This picture is damaged or unsupported", e))?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    Ok(img.into_rgba8())
}

/// Open a picture or a project.
pub fn open(path: &Path) -> Result<Document, IoError> {
    if ext_of(path) == PROJECT_EXT {
        return open_project(path);
    }
    if ext_of(path) == "svg" {
        return open_svg(path);
    }
    let file = File::open(path).map_err(|e| err("Couldn't open the file", e))?;
    let mut reader = ImageReader::new(BufReader::new(file)).with_guessed_format().map_err(|e| err("Couldn't read the file", e))?;
    if reader.format().is_none() {
        reader.set_format(ImageFormat::from_path(path).map_err(|_| IoError("This isn't a picture format Brightwork can read.".into()))?);
    }
    reader.limits(limits());
    let img = decode(reader)?;
    let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Background");
    Document::from_image(img, name).map_err(|e| IoError(e.to_string()))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportOptions {
    /// 1..100, for JPEG.
    pub jpeg_quality: u8,
    /// Colour under transparent areas for formats without alpha (JPEG).
    pub matte: [u8; 3],
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions { jpeg_quality: 90, matte: [255, 255, 255] }
    }
}

/// Write to `path` through a temporary file in the same folder, then rename over the target.
pub fn write_atomically(path: &Path, write: impl FnOnce(&mut BufWriter<File>) -> Result<(), IoError>) -> Result<(), IoError> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("image");
    let tmp: PathBuf = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let result = (|| {
        let file = File::create(&tmp).map_err(|e| err("Couldn't create the file", e))?;
        let mut w = BufWriter::new(file);
        write(&mut w)?;
        let file = w.into_inner().map_err(|e| err("Couldn't finish writing", e.error()))?;
        file.sync_all().map_err(|e| err("Couldn't finish writing", e))?;
        drop(file);
        std::fs::rename(&tmp, path).map_err(|e| err("Couldn't replace the old file", e))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn flatten_onto(img: &RgbaImage, matte: [u8; 3]) -> image::RgbImage {
    let mut out = image::RgbImage::new(img.width(), img.height());
    for (o, p) in out.pixels_mut().zip(img.pixels()) {
        let a = p.0[3] as u32;
        for c in 0..3 {
            o.0[c] = ((p.0[c] as u32 * a + matte[c] as u32 * (255 - a) + 127) / 255) as u8;
        }
    }
    out
}

/// Encode an image in the format its extension names.
pub fn encode(img: &RgbaImage, ext: &str, opts: &ExportOptions, w: &mut impl Write) -> Result<(), IoError> {
    let mut seekable = std::io::Cursor::new(Vec::new());
    let r = match ext {
        "jpg" | "jpeg" => {
            let rgb = flatten_onto(img, opts.matte);
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut seekable, opts.jpeg_quality.clamp(1, 100)).encode_image(&rgb)
        }
        "webp" => image::codecs::webp::WebPEncoder::new_lossless(&mut seekable).encode(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgba8),
        "ico" => {
            if img.width() > 256 || img.height() > 256 {
                return Err(IoError("Icons can be at most 256 × 256. Resize the image first.".into()));
            }
            img.write_to(&mut seekable, ImageFormat::Ico)
        }
        "bmp" => DynamicImage::ImageRgba8(img.clone()).write_to(&mut seekable, ImageFormat::Bmp),
        "gif" => img.write_to(&mut seekable, ImageFormat::Gif),
        "tif" | "tiff" => img.write_to(&mut seekable, ImageFormat::Tiff),
        "tga" => img.write_to(&mut seekable, ImageFormat::Tga),
        "qoi" => img.write_to(&mut seekable, ImageFormat::Qoi),
        "png" => img.write_to(&mut seekable, ImageFormat::Png),
        other => return Err(IoError(format!("Brightwork can't save .{other} files. Use PNG, JPEG, WebP, BMP, TIFF, GIF, TGA, QOI or ICO."))),
    };
    r.map_err(|e| err("Couldn't encode the picture", e))?;
    w.write_all(seekable.get_ref()).map_err(|e| err("Couldn't write the file", e))
}

/// Export the flattened document.
pub fn export(doc: &Document, path: &Path, opts: &ExportOptions) -> Result<(), IoError> {
    let ext = ext_of(path);
    if ext == PROJECT_EXT {
        return save_project(doc, path);
    }
    if ext == "svg" {
        let svg = to_svg(doc)?;
        return write_atomically(path, |w| w.write_all(svg.as_bytes()).map_err(|e| err("Couldn't write the file", e)));
    }
    let img = doc.composite();
    write_atomically(path, |w| encode(&img, &ext, opts, w))
}

/// Open an SVG: its shapes become one vector layer (editable with the Pen tool) on a transparent canvas.
fn open_svg(path: &Path) -> Result<Document, IoError> {
    let text = std::fs::read_to_string(path).map_err(|e| err("Couldn't open the file", e))?;
    let (layer, (w, h)) = crate::vector::from_svg(&text).map_err(|e| IoError(format!("Couldn't read this SVG: {e}")))?;
    let (w, h) = ((w.ceil() as u32).clamp(1, 20000), (h.ceil() as u32).clamp(1, 20000));
    let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Drawing");
    let mut doc = Document::new(w, h, [0, 0, 0, 0]).map_err(|e| IoError(e.to_string()))?;
    doc.layers[0] = crate::Layer::vector(name, layer, w, h);
    Ok(doc)
}

/// A layer SVG can show exactly as shapes: visible vector layer, normal blending, no mask/styles/clipping.
fn plain_vector(l: &crate::Layer) -> bool {
    l.vector.is_some() && l.blend == BlendMode::Normal && (l.mask.is_none() || !l.mask_enabled) && !l.has_effects() && !l.clip
}

/// The picture as SVG. Vector layers on top stay as sharp, editable shapes; everything from the bottom
/// up to the last layer that SVG can't show exactly (photos, adjustments, blend modes, styles) is
/// flattened into one embedded PNG underneath them.
fn to_svg(doc: &Document) -> Result<String, IoError> {
    // group headers hold nothing; a layer in a hidden group is hidden, and group opacity applies
    let visible: Vec<usize> = (0..doc.layers.len()).filter(|&i| !doc.layers[i].is_group && doc.effective(i).0).collect();
    let cut = visible.iter().rev().find(|&&i| !plain_vector(&doc.layers[i])).copied();
    let mut shapes = crate::vector::VectorLayer::default();
    for &i in &visible {
        if cut.is_some_and(|c| i <= c) {
            continue;
        }
        let l = &doc.layers[i];
        for sh in &l.vector.as_ref().expect("plain vector layer").shapes {
            let mut sh = sh.clone();
            sh.opacity *= doc.effective(i).1;
            shapes.shapes.push(sh);
        }
    }
    let mut svg = crate::vector::to_svg(&shapes, doc.width, doc.height);
    if let Some(c) = cut {
        // everything up to the cut, flattened: layers above it are hidden, but group headers stay,
        // so group opacity and visibility still apply to what's below
        let mut below = doc.clone();
        for l in below.layers.iter_mut().skip(c + 1) {
            if !l.is_group {
                l.visible = false;
            }
        }
        let img = below.composite();
        let mut png = Vec::new();
        image::ImageEncoder::write_image(image::codecs::png::PngEncoder::new(&mut png), img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgba8)
            .map_err(|e| err("Couldn't make the SVG", e))?;
        let tag = format!(
            "<image x=\"0\" y=\"0\" width=\"{}\" height=\"{}\" href=\"data:image/png;base64,{}\"/>",
            doc.width,
            doc.height,
            base64(&png)
        );
        let open_end = svg.find("<svg").and_then(|a| svg[a..].find('>').map(|b| a + b + 1)).ok_or_else(|| IoError("Couldn't make the SVG.".into()))?;
        svg.insert_str(open_end, &tag);
    }
    Ok(svg)
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if i <= c.len() { T[(n >> shift & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[derive(Serialize, Deserialize)]
struct ProjectLayer {
    name: String,
    opacity: f32,
    blend: BlendMode,
    visible: bool,
    locked: bool,
    has_mask: bool,
    mask_enabled: bool,
    /// Added in Brightwork 0.2; older projects don't have these fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adjustment: Option<crate::adjust::Adjustment>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    clip: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    effects: Vec<crate::effects::EffectEntry>,
    /// Vector shapes (the layer PNG is still written, so older versions see the pixels).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vector: Option<crate::vector::VectorLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<crate::text::TextLayer>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    group: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    collapsed: bool,
    /// Index (in this file's layer list) of the group this layer is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<usize>,
}

#[derive(Serialize, Deserialize)]
struct ProjectFile {
    app: String,
    version: u32,
    width: u32,
    height: u32,
    active: usize,
    layers: Vec<ProjectLayer>,
    has_selection: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    guides: Vec<crate::document::Guide>,
}

fn png_bytes(img: &RgbaImage) -> Result<Vec<u8>, IoError> {
    let mut c = std::io::Cursor::new(Vec::new());
    img.write_to(&mut c, ImageFormat::Png).map_err(|e| err("Couldn't encode a layer", e))?;
    Ok(c.into_inner())
}

fn gray_png_bytes(img: &GrayImage) -> Result<Vec<u8>, IoError> {
    let mut c = std::io::Cursor::new(Vec::new());
    img.write_to(&mut c, ImageFormat::Png).map_err(|e| err("Couldn't encode a mask", e))?;
    Ok(c.into_inner())
}

pub fn save_project(doc: &Document, path: &Path) -> Result<(), IoError> {
    let meta = ProjectFile {
        app: "Brightwork".into(),
        version: 1,
        width: doc.width,
        height: doc.height,
        active: doc.active,
        layers: doc
            .layers
            .iter()
            .map(|l| ProjectLayer {
                name: l.name.clone(),
                opacity: l.opacity,
                blend: l.blend,
                visible: l.visible,
                locked: l.locked,
                has_mask: l.mask.is_some(),
                mask_enabled: l.mask_enabled,
                adjustment: l.adjustment.clone(),
                clip: l.clip,
                effects: l.effects.clone(),
                vector: l.vector.clone(),
                text: l.text.clone(),
                group: l.is_group,
                collapsed: l.collapsed,
                parent: l.parent.and_then(|pid| doc.layers.iter().position(|x| x.id == pid)),
            })
            .collect(),
        has_selection: doc.selection.is_some(),
        guides: doc.guides.clone(),
    };
    // Encode layers in parallel before touching the disk.
    use rayon::prelude::*;
    let layers: Vec<(Option<Vec<u8>>, Option<Vec<u8>>)> = doc
        .layers
        .par_iter()
        .map(|l| Ok((if l.no_pixels() { None } else { Some(png_bytes(&l.pixels)?) }, l.mask.as_ref().map(|m| gray_png_bytes(m)).transpose()?)))
        .collect::<Result<_, IoError>>()?;
    let selection = doc.selection.as_ref().map(|s| gray_png_bytes(s)).transpose()?;
    write_atomically(path, |w| {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let deflated = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).large_file(true);
        let z = |e: zip::result::ZipError| err("Couldn't write the project", e);
        zip.start_file("document.json", deflated).map_err(z)?;
        zip.write_all(serde_json::to_string_pretty(&meta).unwrap().as_bytes()).map_err(|e| err("Couldn't write the project", e))?;
        for (i, (px, mask)) in layers.iter().enumerate() {
            if let Some(px) = px {
                zip.start_file(format!("layers/{i}.png"), stored.large_file(true)).map_err(z)?;
                zip.write_all(px).map_err(|e| err("Couldn't write the project", e))?;
            }
            if let Some(m) = mask {
                zip.start_file(format!("masks/{i}.png"), stored).map_err(z)?;
                zip.write_all(m).map_err(|e| err("Couldn't write the project", e))?;
            }
        }
        if let Some(s) = &selection {
            zip.start_file("selection.png", stored).map_err(z)?;
            zip.write_all(s).map_err(|e| err("Couldn't write the project", e))?;
        }
        let bytes = zip.finish().map_err(z)?.into_inner();
        w.write_all(&bytes).map_err(|e| err("Couldn't write the project", e))
    })
}

fn read_entry<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Result<Vec<u8>, IoError> {
    let mut f = zip.by_name(name).map_err(|_| IoError(format!("The project is missing {name}.")))?;
    if f.size() > 4 << 30 {
        return Err(IoError("The project contains a part that's too large.".into()));
    }
    let mut v = Vec::with_capacity(f.size() as usize);
    f.read_to_end(&mut v).map_err(|e| err("The project is damaged", e))?;
    Ok(v)
}

pub fn open_project(path: &Path) -> Result<Document, IoError> {
    let file = File::open(path).map_err(|e| err("Couldn't open the project", e))?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).map_err(|e| err("This isn't a Brightwork project, or it's damaged", e))?;
    let meta: ProjectFile = serde_json::from_slice(&read_entry(&mut zip, "document.json")?).map_err(|e| err("The project description is damaged", e))?;
    if meta.version > 1 {
        return Err(IoError("This project was made by a newer version of Brightwork.".into()));
    }
    check_size(meta.width, meta.height).map_err(|e| IoError(e.to_string()))?;
    if meta.layers.is_empty() {
        return Err(IoError("The project has no layers.".into()));
    }
    let size_ok = |w: u32, h: u32, what: &str| {
        if (w, h) != (meta.width, meta.height) { Err(IoError(format!("The project is damaged: {what} has the wrong size."))) } else { Ok(()) }
    };
    let mut layers = vec![];
    for (i, pl) in meta.layers.iter().enumerate() {
        let mut layer = match &pl.adjustment {
            Some(adj) => {
                if !crate::document::can_be_layer(adj) {
                    return Err(IoError(format!("Layer {} is an adjustment this version can't use as a layer.", i + 1)));
                }
                Layer::adjustment(pl.name.clone(), adj.clone())
            }
            None if pl.group => {
                let mut g = Layer::group(pl.name.clone());
                g.collapsed = pl.collapsed;
                g
            }
            None => {
                let px = decode_bytes(&read_entry(&mut zip, &format!("layers/{i}.png"))?)?;
                size_ok(px.width(), px.height(), &format!("layer {}", i + 1))?;
                Layer::new(pl.name.clone(), px)
            }
        };
        layer.clip = pl.clip;
        layer.effects = pl.effects.clone();
        layer.text = pl.text.clone();
        if let Some(v) = &pl.vector {
            layer.vector = Some(v.clone());
            layer.render_vector();
        }
        layer.opacity = pl.opacity.clamp(0.0, 1.0);
        layer.blend = pl.blend;
        layer.visible = pl.visible;
        layer.locked = pl.locked;
        layer.mask_enabled = pl.mask_enabled;
        if pl.has_mask {
            let m = image::load_from_memory(&read_entry(&mut zip, &format!("masks/{i}.png"))?).map_err(|e| err("A layer mask is damaged", e))?.into_luma8();
            size_ok(m.width(), m.height(), "a layer mask")?;
            layer.mask = Some(Arc::new(m));
        }
        layers.push(layer);
    }
    // groups: saved as list positions, restored to the new layer identities
    let ids: Vec<u64> = layers.iter().map(|l| l.id).collect();
    for (l, pl) in layers.iter_mut().zip(&meta.layers) {
        l.parent = pl.parent.and_then(|p| ids.get(p).copied()).filter(|&id| id != l.id);
    }
    let selection = if meta.has_selection {
        let s = image::load_from_memory(&read_entry(&mut zip, "selection.png")?).map_err(|e| err("The selection is damaged", e))?.into_luma8();
        size_ok(s.width(), s.height(), "the selection")?;
        Some(Arc::new(s))
    } else {
        None
    };
    let active = meta.active.min(layers.len() - 1);
    let guides = meta.guides.iter().copied().filter(|g| g.at.is_finite() && g.at >= 0.0 && g.at <= if g.vertical { meta.width } else { meta.height } as f32).collect();
    let mut doc = Document { width: meta.width, height: meta.height, layers, active, selection, guides, picked: vec![] };
    if doc.groups_ok().is_err() || doc.layers.iter().all(|l| l.is_group) {
        // a damaged group layout: keep every layer, drop the groups
        doc.layers.retain(|l| !l.is_group);
        if doc.layers.is_empty() {
            return Err(IoError("The project has no layers.".into()));
        }
        doc.layers.iter_mut().for_each(|l| l.parent = None);
        doc.active = doc.active.min(doc.layers.len() - 1);
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bw-io-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    #[test]
    fn opens_projects_saved_by_version_0_1() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let doc = open(&dir.join("v1.bwork")).unwrap();
        assert_eq!((doc.width, doc.height, doc.layers.len()), (8, 6, 2));
        assert!(doc.layers.iter().all(|l| !l.is_adjustment() && !l.clip));
        let expected = image::open(dir.join("v1-composite.png")).unwrap().into_rgba8();
        assert_eq!(doc.composite(), expected);
    }

    #[test]
    fn groups_round_trip_in_projects() {
        let dir = std::env::temp_dir().join(format!("bw-grp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut doc = Document::new(8, 8, [255, 255, 255, 255]).unwrap();
        doc.new_empty_layer();
        doc.group_active();
        doc.layers[2].opacity = 0.5;
        doc.layers[2].collapsed = true;
        let p = dir.join("g.bwork");
        save_project(&doc, &p).unwrap();
        let back = open(&p).unwrap();
        assert!(back.layers[2].is_group && back.layers[2].collapsed);
        assert_eq!(back.layers[1].parent, Some(back.layers[2].id));
        assert_eq!(back.layers[0].parent, None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn svg_export_picture_keeps_group_opacity() {
        use crate::vector::{VShape, VectorLayer};
        let mut doc = Document::new(10, 10, [0, 0, 0, 0]).unwrap();
        doc.layers[0] = Layer::filled("red", 10, 10, [255, 0, 0, 255]);
        let mut a = VShape::from_polygon(&[(1.0, 1.0), (4.0, 1.0), (4.0, 4.0)], true);
        a.fill = Some([0, 0, 255, 255]);
        doc.add_layer(Layer::vector("shape", VectorLayer { shapes: vec![a] }, 10, 10));
        doc.active = 0;
        doc.group_active(); // [red, G, shape]: red is in a group above the cut
        let g = doc.layers.iter().position(|l| l.is_group).unwrap();
        doc.layers[g].opacity = 0.5;
        let svg = to_svg(&doc).unwrap();
        let b64 = svg.split("base64,").nth(1).unwrap().split('"').next().unwrap();
        let png = unbase64(b64);
        let img = image::load_from_memory(&png).unwrap().into_rgba8();
        let a = img.get_pixel(8, 8).0[3];
        assert!((120..=135).contains(&a), "group opacity lost in the picture: alpha {a}");
    }

    fn unbase64(s: &str) -> Vec<u8> {
        let val = |c: u8| match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            _ => 63,
        };
        let bytes: Vec<u8> = s.bytes().filter(|&c| c != b'=').collect();
        let mut out = vec![];
        for ch in bytes.chunks(4) {
            let v: Vec<u32> = ch.iter().map(|&c| val(c) as u32).collect();
            let n = v.iter().enumerate().fold(0u32, |acc, (i, x)| acc | (x << (18 - 6 * i)));
            for k in 0..ch.len() - 1 {
                out.push((n >> (16 - 8 * k)) as u8);
            }
        }
        out
    }

    #[test]
    fn svg_export_skips_hidden_groups_and_sees_through_headers() {
        use crate::vector::{VShape, VectorLayer};
        let mut doc = Document::new(20, 20, [0, 0, 0, 0]).unwrap();
        doc.layers[0].visible = false;
        let mut a = VShape::from_polygon(&[(1.0, 1.0), (9.0, 1.0), (9.0, 9.0)], true);
        a.fill = Some([255, 0, 0, 255]);
        doc.add_layer(Layer::vector("a", VectorLayer { shapes: vec![a.clone()] }, 20, 20));
        doc.group_active();
        doc.layers[2].opacity = 0.5;
        doc.add_layer(Layer::vector("b", VectorLayer { shapes: vec![a] }, 20, 20));
        let svg = to_svg(&doc).unwrap();
        assert!(!svg.contains("<image"), "a group header shouldn't force a flattened picture");
        assert!(svg.contains("opacity=\"0.5\""), "group opacity is applied");
        doc.layers[2].visible = false;
        let svg2 = to_svg(&doc).unwrap();
        assert_eq!(svg2.matches("<path").count(), 1, "shapes in a hidden group aren't exported");
    }

    #[test]
    fn svg_export_keeps_shapes_and_embeds_the_photo_and_reopens() {
        use crate::vector::{VShape, VectorLayer};
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
        let dir = std::env::temp_dir().join(format!("bw-svg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut doc = Document::new(64, 48, [200, 30, 30, 255]).unwrap();
        let sq = VShape::from_polygon(&[(8.0, 8.0), (40.0, 8.0), (40.0, 40.0), (8.0, 40.0)], true);
        doc.add_layer(crate::Layer::vector("shapes", VectorLayer { shapes: vec![sq] }, 64, 48));
        let p = dir.join("t.svg");
        export(&doc, &p, &ExportOptions::default()).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("data:image/png;base64,"), "photo layer embedded");
        assert!(text.contains("<path"), "shape kept as a path");
        let back = open(&p).unwrap();
        assert_eq!((back.width, back.height), (64, 48));
        let v = back.layers[0].vector.as_ref().expect("reopened as a vector layer");
        assert_eq!(v.shapes.len(), 1);
        // project round trip keeps the shapes
        let proj = dir.join("t.bwork");
        save_project(&doc, &proj).unwrap();
        let again = open(&proj).unwrap();
        assert_eq!(again.layers[1].vector, doc.layers[1].vector);
        assert_eq!(again.layers[1].pixels.get_pixel(20, 20), doc.layers[1].pixels.get_pixel(20, 20));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn adjustment_and_clipped_layers_round_trip() {
        let mut doc = Document::new(6, 4, [100, 100, 100, 255]).unwrap();
        doc.add_layer(Layer::adjustment("Invert", crate::adjust::Adjustment::Invert));
        doc.layers[1].clip = true;
        let p = tmp("adj.bwork");
        save_project(&doc, &p).unwrap();
        let back = open(&p).unwrap();
        assert_eq!(back.layers[1].adjustment, Some(crate::adjust::Adjustment::Invert));
        assert!(back.layers[1].clip);
        assert_eq!(back.composite(), doc.composite());
        assert_eq!(back.composite().get_pixel(0, 0).0, [155, 155, 155, 255]);
    }

    #[test]
    fn project_round_trip_keeps_layers_masks_and_selection() {
        let mut doc = Document::new(6, 4, [10, 20, 30, 255]).unwrap();
        doc.add_layer(Layer::filled("Top", 6, 4, [200, 0, 0, 128]));
        doc.layers[1].opacity = 0.25;
        doc.layers[1].blend = BlendMode::Screen;
        doc.layers[1].mask = Some(Arc::new(GrayImage::from_pixel(6, 4, image::Luma([77]))));
        doc.selection = Some(Arc::new(crate::selection::rect(6, 4, crate::document::Rect::new(1, 1, 2, 2))));
        let p = tmp("a.bwork");
        save_project(&doc, &p).unwrap();
        let back = open(&p).unwrap();
        assert_eq!((back.width, back.height, back.layers.len(), back.active), (6, 4, 2, 1));
        assert_eq!(back.layers[1].name, "Top");
        assert_eq!(back.layers[1].blend, BlendMode::Screen);
        assert_eq!(back.layers[1].pixels.get_pixel(3, 3).0, [200, 0, 0, 128]);
        assert_eq!(back.layers[1].mask.as_ref().unwrap().get_pixel(0, 0).0, [77]);
        assert_eq!(back.composite(), doc.composite());
        assert!(back.selection.is_some());
    }

    #[test]
    fn export_formats_round_trip() {
        let mut doc = Document::new(16, 8, [0, 0, 0, 0]).unwrap();
        doc.layers[0].pixels_mut().put_pixel(3, 3, Rgba([255, 0, 0, 255]));
        for ext in ["png", "webp", "tif", "tga", "qoi", "bmp"] {
            let p = tmp(&format!("x.{ext}"));
            export(&doc, &p, &ExportOptions::default()).unwrap();
            let back = open(&p).unwrap();
            assert_eq!(back.layers[0].pixels.get_pixel(3, 3).0, [255, 0, 0, 255], "{ext}");
            assert_eq!(back.layers[0].pixels.get_pixel(0, 0).0[3], 0, "{ext}");
        }
        let p = tmp("x.jpg");
        export(&doc, &p, &ExportOptions::default()).unwrap();
        let back = open(&p).unwrap();
        assert!(back.layers[0].pixels.get_pixel(0, 0).0[0] > 240, "transparent areas go on white");
    }

    #[test]
    fn bad_files_give_errors_not_panics() {
        let p = tmp("junk.png");
        std::fs::write(&p, b"not a picture at all").unwrap();
        assert!(open(&p).is_err());
        let p = tmp("junk.bwork");
        std::fs::write(&p, b"PK nope").unwrap();
        assert!(open(&p).is_err());
        assert!(open(&tmp("missing.png")).is_err());
        let mut png = vec![];
        RgbaImage::new(4, 4).write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png).unwrap();
        png.truncate(png.len() / 2);
        assert!(decode_bytes(&png).is_err());
        assert!(export(&Document::new(300, 300, [0; 4]).unwrap(), &tmp("big.ico"), &ExportOptions::default()).is_err());
        assert!(export(&Document::new(3, 3, [0; 4]).unwrap(), &tmp("x.psd"), &ExportOptions::default()).is_err());
    }

    #[test]
    fn failed_save_leaves_old_file_alone() {
        let p = tmp("only-this-test/keep.png");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"old").unwrap();
        let r = write_atomically(&p, |_| Err(IoError("boom".into())));
        assert!(r.is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"old");
        let leftovers = std::fs::read_dir(p.parent().unwrap()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(leftovers, 0);
    }
}
