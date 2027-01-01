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
        ("adjustment layers, clipping, masks", Box::new(|| {
            let mut doc = Document::from_image(photo(200, 100), "p").map_err(|e| e.to_string())?;
            let before = doc.composite();
            let mut adj = Layer::adjustment("Invert", Adjustment::Invert);
            adj.mask = Some(Arc::new(selection::rect(200, 100, brightwork_core::Rect::new(0, 0, 100, 100))));
            doc.add_layer(adj);
            let c = doc.composite();
            ensure(c.get_pixel(10, 10) != before.get_pixel(10, 10), "adjustment layer had no effect")?;
            ensure(c.get_pixel(150, 10) == before.get_pixel(150, 10), "adjustment leaked past its mask")?;
            doc.layers[1].clip = true;
            let _ = doc.composite();
            ensure(doc.merge_down(), "couldn't merge the adjustment down")?;
            Ok("ok".into())
        })),
        ("free transform", Box::new(|| {
            let mut doc = Document::from_image(RgbaImage::new(200, 200), "p").map_err(|e| e.to_string())?;
            for y in 50..100 {
                for x in 50..100 {
                    doc.layers[0].pixels_mut().put_pixel(x, y, Rgba([255, 0, 0, 255]));
                }
            }
            let from = transform::content_bounds(&doc.layers[0].pixels, None).ok_or("no content")?;
            let mut p = transform::Placement::identity(from);
            p.sx = 2.0;
            p.sy = 2.0;
            p.angle_deg = 45.0;
            transform::free_transform(&mut doc, from, &p);
            let b = transform::content_bounds(&doc.layers[0].pixels, None).ok_or("content vanished")?;
            ensure(b.w > 130 && b.w < 150, &format!("unexpected size {b:?}"))?;
            Ok(format!("{b:?}"))
        })),
        ("retouch, healing, content-aware fill", Box::new(|| {
            use brightwork_core::retouch::{content_aware_fill, RetouchKind, RetouchStroke};
            let img = Arc::new(photo(400, 300));
            let mut work = (*img).clone();
            for kind in [RetouchKind::dodge(), RetouchKind::burn(), RetouchKind::sponge(), RetouchKind::smudge(), RetouchKind::blur(), RetouchKind::sharpen(), RetouchKind::SpotHeal] {
                let mut s = RetouchStroke::begin(kind.clone(), 40.0, 0.5, 0.15, &img, None);
                for i in 0..20 {
                    s.to(&mut work, 100.0 + i as f32 * 5.0, 150.0, 1.0);
                }
                s.finish(&mut work);
                ensure(!s.dirty.is_empty(), &format!("{kind:?} changed nothing"))?;
            }
            let mut img = photo(400, 300);
            let hole = selection::ellipse(400, 300, 150.0, 100.0, 220.0, 170.0);
            let t = Instant::now();
            let r = content_aware_fill(&mut img, &hole);
            ensure(!r.is_empty(), "content-aware fill did nothing")?;
            Ok(format!("7 brushes; fill in {:?}", t.elapsed()))
        })),
        ("shapes and layer styles", Box::new(|| {
            use brightwork_core::effects::{EffectEntry, LayerEffect};
            use brightwork_core::shapes::{draw, ShapeKind, ShapeStyle};
            let mut img = RgbaImage::new(300, 300);
            for k in [ShapeKind::Rectangle, ShapeKind::Ellipse, ShapeKind::Star { points: 5, inner: 0.4 }, ShapeKind::Arrow { head: 30.0 }, ShapeKind::Polygon { sides: 6 }] {
                draw(&mut img, &k, (20.0, 20.0), (200.0, 200.0), 15.0, &ShapeStyle { fill: Some([0, 0, 255, 255]), stroke: Some(([255, 255, 255, 255], 4.0)) });
            }
            let mut doc = Document::from_image(photo(300, 300), "p").map_err(|e| e.to_string())?;
            let mut l = Layer::new("shapes", img);
            l.effects = LayerEffect::all_defaults().into_iter().map(|effect| EffectEntry { effect, enabled: true }).collect();
            doc.add_layer(l);
            let t = Instant::now();
            let _ = doc.composite();
            Ok(format!("composited 6 styles in {:?}", t.elapsed()))
        })),
        ("vector shapes, SVG", Box::new({
            let dir = dir.to_path_buf();
            move || {
            use brightwork_core::vector::{self, VShape, VectorLayer};
            let mut doc = Document::from_image(photo(300, 200), "p").map_err(|e| e.to_string())?;
            let star = VShape::from_kind(&brightwork_core::shapes::ShapeKind::Star { points: 5, inner: 0.4 }, (20.0, 20.0), (180.0, 180.0), 0.0, Some([0, 0, 255, 255]), Some(vector::VStroke::new([255, 255, 255, 255], 6.0)));
            doc.add_layer(Layer::vector("v", VectorLayer { shapes: vec![star] }, 300, 200));
            transform::resize(&mut doc, 600, 400, transform::Resample::Bilinear).map_err(|e| e.to_string())?;
            ensure(doc.layers[1].vector.is_some(), "resizing lost the shapes")?;
            let p = dir.join("selftest.svg");
            let t = Instant::now();
            io::export(&doc, &p, &io::ExportOptions::default()).map_err(|e| e.to_string())?;
            let back = io::open(&p).map_err(|e| e.to_string())?;
            ensure(back.layers[0].vector.as_ref().is_some_and(|v| v.shapes.len() == 1), "SVG didn't reopen with its shape")?;
            let _ = std::fs::remove_file(&p);
            Ok(format!("star kept through resize; SVG out and back in {:?}", t.elapsed()))
        }})),
        ("editable text", Box::new(|| {
            use brightwork_core::text::{TextLayer, TextStyle};
            let fonts = text::system_fonts();
            let font = fonts.first().map(|f| f.1.clone());
            let t = TextLayer { text: "Editable".into(), font: font.clone(), font_name: "f".into(), style: TextStyle { size: 40.0, ..Default::default() }, x: 10.0, y: 10.0 };
            let mut doc = Document::from_image(photo(300, 100), "p").map_err(|e| e.to_string())?;
            doc.add_layer(Layer::text("Editable", t, 300, 100));
            ensure(doc.layers[1].pixels.pixels().any(|p| p.0[3] > 0), "text drew nothing")?;
            transform::offset_layer(&mut doc, 5, 5);
            ensure(doc.layers[1].text.as_ref().is_some_and(|t| t.x == 15.0), "moving lost the text")?;
            let shape = doc.layers[1].text.as_ref().unwrap().to_shape();
            ensure(shape.paths.len() >= 8, "text to shapes made too few outlines")?;
            Ok(format!("{} letter outlines, font {}", shape.paths.len(), font.map_or("built-in".into(), |p| p.display().to_string())))
        })),
        ("combine shapes", Box::new(|| {
            use brightwork_core::vector::{combine, ellipse_path, BoolOp, VShape, VectorLayer};
            let mut sq = VShape::from_polygon(&[(10.0, 10.0), (90.0, 10.0), (90.0, 90.0), (10.0, 90.0)], true);
            sq.fill = Some([200, 30, 30, 255]);
            let mut c = VShape::new("c", vec![ellipse_path((50.0, 50.0), 25.0, 25.0)]);
            c.fill = Some([0, 0, 0, 255]);
            let mut doc = Document::new(100, 100, [255, 255, 255, 255]).map_err(|e| e.to_string())?;
            doc.add_layer(Layer::vector("square", VectorLayer { shapes: vec![sq.clone()] }, 100, 100));
            doc.add_layer(Layer::vector("circle", VectorLayer { shapes: vec![c.clone()] }, 100, 100));
            doc.combine_shapes(BoolOp::Subtract)?;
            ensure(doc.layers.len() == 2, "the two shape layers weren't merged")?;
            let px = doc.composite();
            ensure(px.get_pixel(50, 50).0 == [255, 255, 255, 255], "the circle didn't cut a hole")?;
            ensure(px.get_pixel(15, 15).0[0] == 200, "the square lost its colour")?;
            for op in BoolOp::ALL {
                ensure(combine(&[sq.clone(), c.clone()], op).is_some_and(|s| !s.paths.is_empty()), op.name())?;
            }
            let n: usize = combine(&[sq.clone(), c.clone()], BoolOp::Subtract).map_or(0, |s| s.paths.iter().map(|p| p.nodes.len()).sum());
            ensure(n > 0 && n <= 20, &format!("the result should be a few editable points, got {n}"))?;
            Ok(format!("unite, subtract, overlap and cut-out all work; result has {n} points"))
        })),
        ("guides and snapping", Box::new({
            let dir = dir.to_path_buf();
            move || {
                use brightwork_core::document::Guide;
                let mut doc = Document::new(400, 300, [255, 255, 255, 255]).map_err(|e| e.to_string())?;
                doc.guides = vec![Guide { vertical: true, at: 120.0 }, Guide { vertical: false, at: 75.0 }];
                let mut tab = crate::app::Tab::new(doc, "t".into(), None);
                tab.view.zoom = 1.0;
                let mut settings = crate::tools::Settings::default();
                let p = crate::canvas::snap_point(&tab, &settings, eframe::egui::vec2(124.0, 71.0), false);
                ensure(p == eframe::egui::vec2(120.0, 75.0), &format!("didn't snap to the guides: {p:?}"))?;
                let p = crate::canvas::snap_point(&tab, &settings, eframe::egui::vec2(60.0, 200.0), false);
                ensure(p == eframe::egui::vec2(60.0, 200.0), "snapped with nothing near")?;
                settings.show_grid = true;
                settings.grid_size = 50.0;
                let p = crate::canvas::snap_point(&tab, &settings, eframe::egui::vec2(53.0, 198.0), false);
                ensure(p == eframe::egui::vec2(50.0, 200.0), &format!("didn't snap to the grid: {p:?}"))?;
                settings.show_grid = false;
                // a layer covering x 100..140 (away from other lines up and down) dragged 17 px right:
                // its left edge lands on the guide at 120
                let mv = crate::canvas::snap_move(&tab, &settings, brightwork_core::Rect::new(100, 200, 40, 40), eframe::egui::vec2(17.0, 0.0), false);
                ensure(mv == (20, 0), &format!("a moved layer didn't snap its edge: {mv:?}"))?;
                // and its centre (70 → 75) onto the horizontal guide
                let mv = crate::canvas::snap_move(&tab, &settings, brightwork_core::Rect::new(100, 50, 40, 40), eframe::egui::vec2(0.0, 3.0), false);
                ensure(mv == (0, 5), &format!("a moved layer didn't snap its centre: {mv:?}"))?;
                // saved with the project, and carried through a crop
                let f = dir.join("selftest-guides.bwork");
                io::save_project(&tab.doc, &f).map_err(|e| e.to_string())?;
                let mut back = io::open(&f).map_err(|e| e.to_string())?;
                let _ = std::fs::remove_file(&f);
                ensure(back.guides == tab.doc.guides, "guides weren't saved")?;
                transform::crop(&mut back, brightwork_core::Rect::new(20, 0, 300, 300)).map_err(|e| e.to_string())?;
                ensure(back.guides.contains(&Guide { vertical: true, at: 100.0 }), "crop didn't move the guide")?;
                Ok("guides, canvas and grid snapping; saved and cropped".into())
            }
        })),
        ("align and space out", Box::new(|| {
            use brightwork_core::transform::{align_layer, distribute, shown_bounds, AlignTo};
            let mut d = Document::new(200, 100, [255, 255, 255, 255]).map_err(|e| e.to_string())?;
            for x in [10u32, 40, 170] {
                let mut img = image::RgbaImage::new(200, 100);
                for yy in 40..60 {
                    for xx in x..x + 20 {
                        img.put_pixel(xx, yy, image::Rgba([0, 0, 0, 255]));
                    }
                }
                d.add_layer(Layer::new(format!("box {x}"), img));
            }
            d.active = 3;
            ensure(align_layer(&mut d, AlignTo::Bottom), "align bottom")?;
            ensure(shown_bounds(&d, 3).is_some_and(|b| b.y + b.h == 100), "not at the bottom edge")?;
            ensure(align_layer(&mut d, AlignTo::VCentre), "align centre")?;
            // group the three boxes and space them out
            d.active = 1;
            d.group_active();
            for _ in 0..2 {
                let g = d.layers.iter().position(|l| l.is_group).ok_or("no group")?;
                ensure(d.move_to(g + 1, g, brightwork_core::document::DropPlace::Into), "into group")?;
            }
            d.active = d.layers.iter().position(|l| l.is_group).ok_or("no group")?;
            distribute(&mut d, true)?;
            let mut xs: Vec<u32> = (1..d.layers.len()).filter(|&i| !d.layers[i].is_group).filter_map(|i| shown_bounds(&d, i)).map(|b| b.x).collect();
            xs.sort();
            ensure(xs == [10, 90, 170], &format!("spacing came out {xs:?}"))?;
            Ok("edges, centres and even spacing".into())
        })),
        ("layer groups", Box::new({
            let dir = dir.to_path_buf();
            move || {
                let mut doc = Document::from_image(photo(120, 80), "p").map_err(|e| e.to_string())?;
                doc.add_layer(Layer::filled("red", 120, 80, [255, 0, 0, 255]));
                doc.group_active();
                let g = doc.active;
                doc.layers[g].visible = false;
                ensure(doc.composite().get_pixel(5, 5) == doc.layers[0].pixels.get_pixel(5, 5), "hiding a group didn't hide its layers")?;
                doc.layers[g].visible = true;
                transform::offset_layer(&mut doc, 10, 0);
                ensure(doc.layers[1].pixels.get_pixel(5, 5).0[3] == 0, "moving the group didn't move its layer")?;
                let p = dir.join("selftest-groups.bwork");
                io::save_project(&doc, &p).map_err(|e| e.to_string())?;
                let back = io::open(&p).map_err(|e| e.to_string())?;
                let _ = std::fs::remove_file(&p);
                ensure(back.layers[2].is_group && back.layers[1].parent == Some(back.layers[2].id), "groups weren't kept in the project")?;
                back.groups_ok()?;
                // a mixed bag of group operations keeps every layer inside its group
                let mut d = back.clone();
                d.new_empty_layer();
                d.group_active();
                d.move_layer(false);
                d.duplicate_layer();
                d.move_layer(true);
                d.groups_ok()?;
                d.active = d.layers.len() - 1;
                d.merge_down();
                d.groups_ok()?;
                // drag the bottom layer into the top group, then back out below everything
                d.active = d.layers.len() - 1;
                d.new_group();
                let g = d.active;
                ensure(d.move_to(0, g, brightwork_core::document::DropPlace::Into), "drag into group")?;
                let inside = d.active;
                ensure(d.layers[inside].parent.is_some(), "dragged layer isn't in the group")?;
                ensure(d.move_to(inside, 0, brightwork_core::document::DropPlace::Below), "drag out")?;
                ensure(d.active == 0 && d.layers[0].parent.is_none(), "dragged layer didn't leave the group")?;
                d.groups_ok()?;
                Ok("hide, move and save work".into())
            }
        })),
        ("picking several layers", Box::new(|| {
            use brightwork_core::document::DropPlace;
            use transform::{align_layer, distribute, offset_picked, shown_bounds, AlignTo};
            let mut d = Document::new(200, 100, [0, 0, 0, 0]).map_err(|e| e.to_string())?;
            for x in [10u32, 40, 170] {
                let mut img = image::RgbaImage::new(200, 100);
                for y in 20..30 {
                    for dx in 0..10 {
                        img.put_pixel(x + dx, y + x / 10, image::Rgba([0, 0, 255, 255]));
                    }
                }
                d.add_layer(Layer::new(format!("box {x}"), img));
            }
            // Ctrl-click two, Shift-click a run
            d.pick_only(1);
            d.toggle_pick(3);
            ensure(d.picks() == vec![1, 3], "Ctrl-click didn't add a layer")?;
            d.pick_only(1);
            d.pick_range(3);
            ensure(d.picks() == vec![1, 2, 3], "Shift-click didn't pick the run")?;
            // line up with each other, space out, move together
            ensure(align_layer(&mut d, AlignTo::Top), "align")?;
            ensure((1..=3).all(|i| shown_bounds(&d, i).is_some_and(|b| b.y == 21)), "tops didn't line up with the highest")?;
            distribute(&mut d, true)?;
            let xs: Vec<u32> = (1..=3).filter_map(|i| shown_bounds(&d, i)).map(|b| b.x).collect();
            ensure(xs == [10, 90, 170], &format!("spacing came out {xs:?}"))?;
            offset_picked(&mut d, 0, 5);
            ensure((1..=3).all(|i| shown_bounds(&d, i).is_some_and(|b| b.y == 26)), "didn't all move")?;
            // drag them under the background, group them, delete them
            ensure(d.move_picked_to(0, DropPlace::Below), "drag")?;
            ensure(d.layers[3].name == "Background" && d.picks() == vec![0, 1, 2], "dragged layers out of order")?;
            d.group_picked();
            d.groups_ok()?;
            let g = d.layers[d.active].id;
            ensure(d.layers.iter().filter(|l| l.parent == Some(g)).count() == 3, "group didn't take all three")?;
            ensure(d.delete_layer() && d.layers.len() == 1, "deleting the group")?;
            Ok("Ctrl- and Shift-click; line up, space out, move, drag, group, delete".into())
        })),
        ("opening files from Explorer", Box::new({
            let dir = dir.to_path_buf();
            move || {
                // a second copy hands its files to the running one
                crate::instance::use_port_file(dir.join("selftest-instance.port"));
                let rx = crate::instance::listen(eframe::egui::Context::default()).ok_or("couldn't listen")?;
                let pic = dir.join("selftest-handoff.png");
                image::RgbaImage::new(4, 4).save(&pic).map_err(|e| e.to_string())?;
                let sent = crate::instance::hand_off(std::slice::from_ref(&pic));
                let got = rx.recv_timeout(std::time::Duration::from_secs(3));
                let _ = std::fs::remove_file(&pic);
                let _ = std::fs::remove_file(dir.join("selftest-instance.port"));
                ensure(sent, "the running copy didn't take the file")?;
                let got = got.map_err(|_| "no file arrived")?;
                ensure(got.file_name() == pic.file_name(), &format!("wrong file arrived: {}", got.display()))?;
                ensure(!got.to_string_lossy().starts_with("\\\\?\\"), &format!("path came with a \\\\?\\ prefix: {}", got.display()))?;
                // a stale port file (after a crash) just means: start normally
                ensure(!crate::instance::hand_off(&[]), "handed off nothing")?;
                // the Windows entries point at the program and only offer pictures
                let e = crate::winshell::entries("C:\\Apps\\Brightwork.exe");
                ensure(e.iter().any(|(k, _, v)| k == "Brightwork.Project\\shell\\open\\command" && v == "\"C:\\Apps\\Brightwork.exe\" \"%1\""), "project command")?;
                ensure(!e.iter().any(|(k, n, _)| k == ".jpg" && n.is_empty()), "took over pictures")?;
                Ok(format!("hand-off works; {} file-type entries", e.len()))
            }
        })),
        ("select colour range", Box::new(|| {
            let img = photo(300, 200);
            let c = img.get_pixel(150, 100).0;
            let m = selection::color_range(&img, [c[0], c[1], c[2]], 50.0);
            ensure(m.get_pixel(150, 100).0[0] == 255, "the picked colour itself wasn't selected")?;
            ensure(m.as_raw().iter().any(|&v| v == 0), "everything was selected")?;
            Ok("ok".into())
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
