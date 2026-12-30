//! `brightwork --selftest <report file>`: runs the editing engine end to end without a window,
//! writes what passed and failed to the report, and exits non-zero on any failure.
//! Used to check a Windows build over SSH.

use brightwork_core::adjust::Adjustment;
use brightwork_core::filter::Filter;
use brightwork_core::history::History;
use brightwork_core::io::{self, ExportOptions};
use brightwork_core::paint::Brush;
use brightwork_core::transform::{self, Resample, Turn};
use brightwork_core::{selection, text, Document, Layer};
use image::{Rgba, RgbaImage};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

type Check = Result<String, String>;

fn ensure(ok: bool, what: &str) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what.to_string()) }
}

fn photo(w: u32, h: u32) -> RgbaImage {
    RgbaImage::from_fn(w, h, |x, y| Rgba([(x * 255 / w) as u8, (y * 255 / h) as u8, ((x + y) % 256) as u8, 255]))
}

fn checks(dir: &Path) -> Vec<(&'static str, Box<dyn FnOnce() -> Check>)> {
    let d = dir.to_path_buf();
    let d2 = d.clone();
    let d3 = d.clone();
    vec![
        ("layers and blending", Box::new(|| {
            let mut doc = Document::from_image(photo(400, 300), "p").map_err(|e| e.to_string())?;
            let mut top = RgbaImage::from_pixel(400, 300, Rgba([255, 0, 0, 255]));
            top.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
            let mut l = Layer::new("red", top);
            l.opacity = 0.5;
            doc.add_layer(l);
            let c = doc.composite();
            let p = c.get_pixel(200, 150);
            ensure(p[0] > 150 && p[3] == 255, "50% red layer did not blend")?;
            ensure(c.get_pixel(0, 0) == &Rgba([0, 0, 0, 255]), "transparent pixel hid the layer below")?;
            Ok(format!("{} layers", doc.layers.len()))
        })),
        ("brush stroke and undo", Box::new(|| {
            let mut doc = Document::from_image(photo(400, 300), "p").map_err(|e| e.to_string())?;
            let mut hist = History::new(brightwork_core::history::DEFAULT_BUDGET);
            let before = doc.clone();
            let brush = Brush { size: 20.0, color: [255, 255, 255, 255], ..Default::default() };
            let pts: Vec<(f32, f32)> = (0..30).map(|i| (20.0 + i as f32 * 12.0, 150.0)).collect();
            let (img, _) = crate::canvas::stroke_for_test(&doc.active_layer().pixels, brush, &pts);
            doc.active_layer_mut().pixels = Arc::new(img);
            ensure(doc.composite().get_pixel(200, 150) == &Rgba([255, 255, 255, 255]), "stroke didn't paint")?;
            hist.record_state("Brush", before, &doc);
            hist.undo(&mut doc);
            ensure(doc.composite().get_pixel(200, 150) != &Rgba([255, 255, 255, 255]), "undo didn't remove the stroke")?;
            hist.redo(&mut doc);
            ensure(doc.composite().get_pixel(200, 150) == &Rgba([255, 255, 255, 255]), "redo didn't bring it back")?;
            Ok("painted, undone, redone".into())
        })),
        ("every adjustment", Box::new(|| {
            let mut n = 0;
            for a in Adjustment::all_defaults() {
                let mut img = photo(300, 200);
                a.apply(&mut img, None);
                n += 1;
            }
            let mask = selection::ellipse(300, 200, 50.0, 50.0, 250.0, 150.0);
            let mut img = photo(300, 200);
            let orig = img.clone();
            Adjustment::Invert.apply(&mut img, Some(&mask));
            ensure(img.get_pixel(0, 0) == orig.get_pixel(0, 0), "adjustment leaked outside the selection")?;
            ensure(img.get_pixel(150, 100) != orig.get_pixel(150, 100), "adjustment didn't apply inside the selection")?;
            Ok(format!("{n} adjustments"))
        })),
        ("every filter", Box::new(|| {
            let mut n = 0;
            let t = Instant::now();
            for f in Filter::all_defaults() {
                let mut img = photo(300, 200);
                f.apply(&mut img, None);
                n += 1;
            }
            let mut big = photo(4000, 3000);
            let t2 = Instant::now();
            Filter::GaussianBlur(brightwork_core::filter::GaussianBlur { radius: 30.0 }).apply(&mut big, None);
            Ok(format!("{n} filters in {:?}; 12 MP blur r30 in {:?}", t.elapsed(), t2.elapsed()))
        })),
        ("resize, rotate, crop, flip", Box::new(|| {
            let mut doc = Document::from_image(photo(400, 300), "p").map_err(|e| e.to_string())?;
            transform::resize(&mut doc, 200, 150, Resample::Lanczos).map_err(|e| e.to_string())?;
            ensure((doc.width, doc.height) == (200, 150), "resize size wrong")?;
            transform::turn(&mut doc, Turn::Cw90);
            ensure((doc.width, doc.height) == (150, 200), "turn size wrong")?;
            transform::rotate(&mut doc, 30.0, true, [0, 0, 0, 0]).map_err(|e| e.to_string())?;
            ensure(doc.width > 150 && doc.height > 200, "rotate didn't enlarge the canvas")?;
            transform::crop(&mut doc, brightwork_core::Rect::new(10, 10, 50, 40)).map_err(|e| e.to_string())?;
            ensure((doc.width, doc.height) == (50, 40), "crop size wrong")?;
            Ok("ok".into())
        })),
        ("text", Box::new(|| {
            let font = text::builtin_font();
            let mut img = RgbaImage::new(300, 100);
            let style = text::TextStyle { size: 40.0, color: [255, 255, 255, 255], ..Default::default() };
            text::draw(&mut img, &font, "Brightwork", 10.0, 10.0, &style);
            ensure(img.pixels().any(|p| p[3] > 200), "no text drawn")?;
            let fonts = text::system_fonts();
            Ok(format!("{} system fonts found", fonts.len()))
        })),
        ("project save and reopen", Box::new(move || {
            let mut doc = Document::from_image(photo(320, 240), "p").map_err(|e| e.to_string())?;
            doc.new_empty_layer();
            doc.selection = Some(Arc::new(selection::rect(320, 240, brightwork_core::Rect::new(10, 10, 100, 100))));
            let p = d.join("selftest.bwork");
            io::save_project(&doc, &p).map_err(|e| e.to_string())?;
            let back = io::open_project(&p).map_err(|e| e.to_string())?;
            ensure(back.layers.len() == 2 && back.selection.is_some(), "layers or selection lost")?;
            ensure(back.composite() == doc.composite(), "pixels changed")?;
            let _ = std::fs::remove_file(&p);
            Ok("2 layers + selection kept".into())
        })),
        ("export every format", Box::new(move || {
            let doc = Document::from_image(photo(64, 48), "p").map_err(|e| e.to_string())?;
            let mut done = vec![];
            for ext in io::SAVE_EXTS.iter().filter(|e| **e != io::PROJECT_EXT) {
                let p = d2.join(format!("selftest.{ext}"));
                io::export(&doc, &p, &ExportOptions::default()).map_err(|e| format!("{ext}: {e}"))?;
                let back = io::open(&p).map_err(|e| format!("{ext} reopen: {e}"))?;
                ensure((back.width, back.height) == (64, 48), &format!("{ext}: size changed"))?;
                let _ = std::fs::remove_file(&p);
                done.push(*ext);
            }
            Ok(done.join(" "))
        })),
        ("bad files are refused cleanly", Box::new(move || {
            let p = d3.join("selftest-bad.png");
            std::fs::write(&p, b"not an image").map_err(|e| e.to_string())?;
            let r = io::open(&p);
            let _ = std::fs::remove_file(&p);
            ensure(r.is_err(), "garbage opened as an image")?;
            ensure(io::decode_bytes(&[0x89, b'P', b'N', b'G']).is_err(), "truncated PNG accepted")?;
            Ok("refused".into())
        })),
    ]
}

pub fn run(out: &Path) -> ExitCode {
    let dir = std::env::temp_dir();
    let mut report = format!("Brightwork {} self-test\n", env!("CARGO_PKG_VERSION"));
    let mut failed = 0;
    for (name, check) in checks(&dir) {
        let t = Instant::now();
        let r = catch_unwind(AssertUnwindSafe(check)).unwrap_or_else(|e| Err(format!("crashed: {}", crate::jobs::panic_text(&e))));
        match r {
            Ok(msg) => report += &format!("pass  {name}: {msg} ({:?})\n", t.elapsed()),
            Err(msg) => {
                failed += 1;
                report += &format!("FAIL  {name}: {msg}\n");
            }
        }
    }
    report += if failed == 0 { "selftest ok\n" } else { "selftest FAILED\n" };
    let _ = std::fs::write(out, &report);
    if failed == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
