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
    &["png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff", "gif", "ico", "tga", "qoi", "pnm", "ppm", "pgm", "exr", "hdr", "dds", "avif", PROJECT_EXT];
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
    let img = doc.composite();
    write_atomically(path, |w| encode(&img, &ext, opts, w))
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
            })
            .collect(),
        has_selection: doc.selection.is_some(),
    };
    // Encode layers in parallel before touching the disk.
    use rayon::prelude::*;
    let layers: Vec<(Option<Vec<u8>>, Option<Vec<u8>>)> = doc
        .layers
        .par_iter()
        .map(|l| Ok((if l.is_adjustment() { None } else { Some(png_bytes(&l.pixels)?) }, l.mask.as_ref().map(|m| gray_png_bytes(m)).transpose()?)))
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
            None => {
                let px = decode_bytes(&read_entry(&mut zip, &format!("layers/{i}.png"))?)?;
                size_ok(px.width(), px.height(), &format!("layer {}", i + 1))?;
                Layer::new(pl.name.clone(), px)
            }
        };
        layer.clip = pl.clip;
        layer.effects = pl.effects.clone();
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
    let selection = if meta.has_selection {
        let s = image::load_from_memory(&read_entry(&mut zip, "selection.png")?).map_err(|e| err("The selection is damaged", e))?.into_luma8();
        size_ok(s.width(), s.height(), "the selection")?;
        Some(Arc::new(s))
    } else {
        None
    };
    let active = meta.active.min(layers.len() - 1);
    Ok(Document { width: meta.width, height: meta.height, layers, active, selection })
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
