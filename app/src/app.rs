//! The application: open documents (tabs), menus, shortcuts, background jobs and the overall layout.

use crate::canvas::{Interaction, View};
use crate::dialogs::{Dialog, Effect};
use crate::display::Display;
use crate::jobs::{self, Job, Poll};
use crate::tools::{Settings, Tool};
use brightwork_core::history::History;
use brightwork_core::io::{self, ExportOptions};
use brightwork_core::{selection, transform, Document, Layer, Rect};
use eframe::egui::{self, Color32, Key, KeyboardShortcut, Modifiers};
use image::RgbaImage;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Tab {
    /// Identity for recovery files and job routing.
    pub slot: u64,
    pub title: String,
    /// The picture this came from, or was last exported to.
    pub path: Option<PathBuf>,
    /// The project file it's saved as, if any.
    pub project: Option<PathBuf>,
    pub doc: Document,
    pub history: History,
    pub display: Display,
    pub view: View,
    pub interaction: Interaction,
    /// Live preview of an effect dialog: (generation shown, the active layer as it would be).
    pub preview: Option<(u64, Arc<RgbaImage>)>,
    /// History version last written to the recovery folder.
    pub autosaved: u64,
    /// Cached marching-ants outline and the selection it was made from.
    pub outline: Option<(usize, Vec<[(u32, u32); 2]>)>,
    /// Paint tools work on the active layer's mask instead of its pixels.
    pub edit_mask: bool,
    /// A layer property being dragged (opacity): the document before, committed when the drag ends.
    pub pending: Option<(String, Document)>,
    /// Pen tool: the selected vector shape and point.
    pub pen: crate::pen::PenSelection,
    /// Something worth telling the user about the last change (shown once).
    pub note: Option<String>,
    /// A guide being dragged (out of a ruler, or an existing one with the Move tool).
    pub guide_drag: Option<crate::canvas::GuideDrag>,
    /// What the layer being moved covered when the drag started (for snapping its edges).
    pub move_bounds: Option<brightwork_core::Rect>,
}

impl Tab {
    pub fn new(doc: Document, title: String, path: Option<PathBuf>) -> Self {
        let display = Display::new(&doc);
        let project = path.as_ref().filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(io::PROJECT_EXT))).cloned();
        Tab {
            slot: next_slot(),
            note: None,
            guide_drag: None,
            move_bounds: None,
            title,
            path,
            project,
            doc,
            history: History::default(),
            display,
            view: View::default(),
            interaction: Interaction::None,
            preview: None,
            autosaved: 0,
            outline: None,
            pending: None,
            pen: Default::default(),
            edit_mask: false,
        }
    }

    pub fn dirty(&self) -> bool {
        self.history.is_dirty()
    }

    /// Record a whole-document change made since `before` and refresh the screen.
    pub fn commit(&mut self, label: &str, before: Document) {
        self.doc.tidy_picks();
        // a shape or text layer that just became plain pixels: say so (it's easy to miss)
        for l in &self.doc.layers {
            if l.vector.is_some() || l.text.is_some() || l.no_pixels() {
                continue;
            }
            if let Some(b) = before.layers.iter().find(|b| b.id == l.id) {
                let what = if b.text.is_some() { "text" } else if b.vector.is_some() { "shapes" } else { continue };
                self.note = Some(format!("\"{}\" is now a pixel layer: its {what} can't be edited any more. Undo (Ctrl+Z) to get them back.", l.name));
                break;
            }
        }
        self.history.record_state(label, before, &self.doc);
        self.display.invalidate_all();
        self.outline = None;
    }

    pub fn refresh(&mut self) {
        self.display.invalidate_all();
        self.outline = None;
    }
}

fn next_slot() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    (t << 8) ^ N.fetch_add(1, Ordering::Relaxed)
}

pub enum JobOut {
    Opened { path: PathBuf, doc: Document },
    Edited { slot: u64, label: String, before: Document, after: Document },
    Saved { slot: u64, path: PathBuf, version: u64, project: bool },
    Preview { slot: u64, generation: u64, layer: Arc<RgbaImage> },
    Autosaved,
}

pub struct App {
    pub tabs: Vec<Tab>,
    pub current: usize,
    pub tool: Tool,
    pub settings: Settings,
    pub primary: [u8; 4],
    pub secondary: [u8; 4],
    pub dialog: Option<Dialog>,
    pub jobs: Vec<Job<JobOut>>,
    pub preview_job: Option<Job<JobOut>>,
    pub preview_gen: u64,
    pub toast: Option<(String, Instant, bool)>,
    pub touch_mode: bool,
    /// Phone-sized window: tools along the bottom, layers in a pull-up sheet.
    pub compact: bool,
    /// Compact layout: the layers/history sheet is open.
    pub sheet: bool,
    /// Compact layout: the ☰ menu panel is open.
    pub menu_sheet: bool,
    /// Where the top bar ends (the menu panel opens just below it).
    pub top_bar_bottom: f32,
    /// The compact setting the style was last built for.
    styled_compact: bool,
    /// Text size was chosen this session (until then, new text is sized to the picture).
    pub text_sized: bool,
    /// Touch: tapping layer rows adds them to the picked layers (what Ctrl-click does).
    pub pick_many: bool,
    /// Files sent over by a second copy of Brightwork (opened from Explorer while this one runs).
    pub incoming: Option<std::sync::mpsc::Receiver<PathBuf>>,
    touch_mode_auto: bool,
    pub export: ExportOptions,
    pub recent: Vec<PathBuf>,
    pub last_dir: Option<PathBuf>,
    last_autosave: Instant,
    /// Tabs waiting for "save changes?" before closing; `close_window` when the whole window is closing.
    pub closing: Vec<u64>,
    pub close_window: bool,
    allowed_to_close: bool,
    pub show_right_panel: bool,
    pub fonts: Option<Vec<(String, PathBuf)>>,
    pub shot: Option<crate::shot::Shot>,
}

const AUTOSAVE_EVERY: Duration = Duration::from_secs(120);

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, files: Vec<PathBuf>) -> Self {
        let stored = |k: &str| cc.storage.and_then(|s| s.get_string(k));
        let mut app = App {
            tabs: vec![],
            current: 0,
            tool: Tool::Brush,
            settings: Settings::default(),
            primary: [0, 0, 0, 255],
            secondary: [255, 255, 255, 255],
            dialog: None,
            jobs: vec![],
            preview_job: None,
            preview_gen: 0,
            toast: None,
            touch_mode: stored("touch_mode").as_deref() == Some("1") || cfg!(target_os = "android"),
            compact: false,
            sheet: false,
            menu_sheet: false,
            top_bar_bottom: 60.0,
            styled_compact: false,
            text_sized: false,
            pick_many: false,
            incoming: None,
            touch_mode_auto: stored("touch_mode_auto").as_deref() != Some("0"),
            export: ExportOptions::default(),
            recent: stored("recent").map(|s| s.lines().map(PathBuf::from).collect()).unwrap_or_default(),
            last_dir: stored("last_dir").map(PathBuf::from),
            last_autosave: Instant::now(),
            closing: vec![],
            close_window: false,
            allowed_to_close: false,
            show_right_panel: true,
            fonts: None,
            shot: crate::shot::from_env(),
        };
        if let Some(q) = stored("jpeg_quality").and_then(|s| s.parse().ok()) {
            app.export.jpeg_quality = q;
        }
        // on Android an earlier build mistook fingers for a pen and turned this on
        app.settings.fingers_pan = stored("fingers_pan").as_deref() == Some("1") && !cfg!(target_os = "android");
        app.settings.show_rulers = stored("rulers").as_deref() == Some("1");
        app.settings.show_grid = stored("grid").as_deref() == Some("1");
        app.settings.snap = stored("snap").as_deref() != Some("0");
        if let Some(g) = stored("grid_size").and_then(|s| s.parse::<f32>().ok()).filter(|g| g.is_finite() && *g >= 1.0) {
            app.settings.grid_size = g;
        }
        crate::panels::apply_style(&cc.egui_ctx, app.touch_mode, false);
        for f in files {
            app.open_path(&cc.egui_ctx, f);
        }
        let left = crate::recovery::leftovers();
        if !left.is_empty() {
            app.dialog = Some(Dialog::Recover(left));
        }
        app
    }

    pub fn tab(&self) -> Option<&Tab> {
        self.tabs.get(self.current)
    }
    pub fn tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.current)
    }
    pub fn busy(&self) -> Option<&str> {
        self.jobs.first().map(|j| j.label.as_str())
    }

    pub fn say(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now(), false));
    }
    pub fn error(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now(), true));
    }

    // ---------- files ----------

    pub fn new_document(&mut self, w: u32, h: u32, bg: [u8; 4]) {
        match Document::new(w, h, bg) {
            Ok(doc) => {
                let n = self.tabs.len() + 1;
                self.add_tab(Tab::new(doc, format!("Untitled {n}"), None));
            }
            Err(e) => self.error(e.to_string()),
        }
    }

    pub fn add_tab(&mut self, tab: Tab) {
        self.tabs.push(tab);
        self.current = self.tabs.len() - 1;
    }

    pub fn open_dialog(&mut self, ctx: &egui::Context) {
        if !crate::platform::HAS_FILE_DIALOGS {
            let start = self.last_dir.clone().filter(|d| d.is_dir()).unwrap_or_else(|| crate::platform::browse_places()[0].1.clone());
            self.dialog = Some(Dialog::browse(start));
            return;
        }
        for f in crate::platform::pick_open(self.last_dir.as_ref(), io::OPEN_EXTS) {
            self.open_path(ctx, f);
        }
    }

    pub fn open_path(&mut self, ctx: &egui::Context, path: PathBuf) {
        if let Some(i) = self.tabs.iter().position(|t| t.path.as_deref() == Some(&path) || t.project.as_deref() == Some(&path)) {
            self.current = i;
            return;
        }
        self.last_dir = path.parent().map(Path::to_path_buf);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("picture").to_string();
        let p = path.clone();
        self.jobs.push(jobs::spawn(format!("Opening {name}"), ctx, move || {
            io::open(&p).map(|doc| JobOut::Opened { path: p, doc }).map_err(|e| e.to_string())
        }));
    }

    fn remember(&mut self, path: &Path) {
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_path_buf());
        self.recent.truncate(12);
    }

    /// Save as a project (keeps layers). Returns false if the user cancelled.
    pub fn save(&mut self, ctx: &egui::Context, ask: bool) -> bool {
        let Some(tab) = self.tab() else { return false };
        let target = if ask { None } else { tab.project.clone() };
        let target = match target {
            Some(t) => t,
            None => {
                let stem = Path::new(&tab.title).file_stem().and_then(|s| s.to_str()).unwrap_or("Untitled").to_string();
                match crate::platform::pick_save(self.last_dir.as_ref(), &format!("{stem}.{}", io::PROJECT_EXT), &[("Brightwork project", &[io::PROJECT_EXT])]) {
                    Some(p) => p,
                    None => return false,
                }
            }
        };
        self.write(ctx, target, true);
        true
    }

    /// Export the flattened picture.
    pub fn export_as(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tab() else { return };
        let stem = Path::new(&tab.title).file_stem().and_then(|s| s.to_str()).unwrap_or("Untitled").to_string();
        if !crate::platform::HAS_FILE_DIALOGS {
            self.dialog = Some(Dialog::ExportFormat(stem));
            return;
        }
        let filters: &[(&str, &[&str])] = &[
            ("PNG", &["png"]),
            ("JPEG", &["jpg", "jpeg"]),
            ("WebP (lossless)", &["webp"]),
            ("TIFF", &["tif", "tiff"]),
            ("BMP", &["bmp"]),
            ("GIF", &["gif"]),
            ("TGA", &["tga"]),
            ("QOI", &["qoi"]),
            ("Icon", &["ico"]),
            ("SVG (shapes stay sharp)", &["svg"]),
        ];
        if let Some(p) = crate::platform::pick_save(self.last_dir.as_ref(), &format!("{stem}.png"), filters) {
            self.export_to(ctx, p);
        }
    }

    /// Export to a chosen path (asks for JPEG quality first).
    pub fn export_to(&mut self, ctx: &egui::Context, mut p: PathBuf) {
        {
            if p.extension().is_none() {
                p.set_extension("png");
            }
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if matches!(ext.as_str(), "jpg" | "jpeg") {
                self.dialog = Some(Dialog::JpegQuality(p));
            } else {
                self.write(ctx, p, false);
            }
        }
    }

    pub fn write(&mut self, ctx: &egui::Context, path: PathBuf, project: bool) {
        let Some(tab) = self.tab() else { return };
        let (doc, slot, version) = (tab.doc.clone(), tab.slot, tab.history.version());
        let opts = self.export.clone();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
        self.jobs.push(jobs::spawn(format!("Saving {name}"), ctx, move || {
            let r = if project { io::save_project(&doc, &path) } else { io::export(&doc, &path, &opts) };
            r.map(|_| JobOut::Saved { slot, path, version, project }).map_err(|e| e.to_string())
        }));
    }

    // ---------- edits ----------

    /// Run a whole-document change on a worker thread; it becomes one undo step.
    pub fn edit_in_background(&mut self, ctx: &egui::Context, label: &str, work: impl FnOnce(&mut Document) -> Result<(), String> + Send + 'static) {
        let Some(tab) = self.tab() else { return };
        let (before, slot) = (tab.doc.clone(), tab.slot);
        let label = label.to_string();
        let l2 = label.clone();
        self.jobs.push(jobs::spawn(label, ctx, move || {
            let mut after = before.clone();
            work(&mut after)?;
            Ok(JobOut::Edited { slot, label: l2, before, after })
        }));
    }

    /// A quick whole-document change on the UI thread.
    pub fn edit(&mut self, label: &str, work: impl FnOnce(&mut Document) -> Result<bool, String>) {
        let Some(tab) = self.tab_mut() else { return };
        let before = tab.doc.clone();
        match work(&mut tab.doc) {
            Ok(true) => tab.commit(label, before),
            Ok(false) => {}
            Err(e) => self.error(e),
        }
    }

    /// Will painting go to the active layer's mask? (Always for adjustment layers; otherwise when chosen in the Layers panel.)
    pub fn paints_mask(&self) -> bool {
        self.tab().is_some_and(|t| {
            let l = t.doc.active_layer();
            l.mask.is_some() && (t.edit_mask || l.is_adjustment())
        })
    }

    /// Refuse pixel edits on adjustment layers (they have no pixels), with a hint.
    pub fn no_pixels(&mut self) -> bool {
        let (adj, group) = self.tab().map_or((false, false), |t| (t.doc.active_layer().is_adjustment(), t.doc.active_layer().is_group));
        if adj {
            self.error("This is an adjustment layer: it has no pixels. Pick a normal layer, or paint on its mask to limit where it applies.");
        } else if group {
            self.error("This is a group: pick one of the layers inside it to paint or edit.");
        }
        adj || group
    }

    /// The active layer can't take a pixel edit (locked, or an adjustment layer). Says why.
    pub fn layer_locked(&mut self) -> bool {
        self.lock_only() || self.no_pixels()
    }

    pub fn lock_only(&mut self) -> bool {
        let locked = self.tab().is_some_and(|t| t.doc.locked_at(t.doc.active));
        if locked {
            self.error("This layer is locked. Unlock it in the Layers panel to change it.");
        }
        locked
    }

    /// Apply an effect (adjustment or filter) to the active layer, inside the selection.
    pub fn apply_effect(&mut self, ctx: &egui::Context, effect: Effect) {
        if self.layer_locked() {
            return;
        }
        // Use the live preview if it's for exactly these settings.
        let generation = self.preview_gen;
        if let Some(tab) = self.tab_mut() {
            if let Some((g, layer)) = tab.preview.take() {
                if g == generation {
                    let before = tab.doc.clone();
                    let l = tab.doc.active_layer_mut();
                    l.pixels = layer;
                    l.vector = None; // filtered pixels: no longer drawn from shapes
                    tab.commit(effect.name(), before);
                    return;
                }
            }
        }
        let name = effect.name();
        self.edit_in_background(ctx, name, move |doc| {
            let sel = doc.selection.clone();
            let layer = doc.active_layer_mut();
            effect.apply(layer.pixels_mut(), sel.as_deref());
            Ok(())
        });
    }

    /// Recompute the effect preview for the current dialog settings.
    pub fn request_preview(&mut self, ctx: &egui::Context, effect: Effect) {
        self.preview_gen += 1;
        let generation = self.preview_gen;
        let Some(tab) = self.tab() else { return };
        let (pixels, sel, slot) = (tab.doc.active_layer().pixels.clone(), tab.doc.selection.clone(), tab.slot);
        // A newer request supersedes an older one; the stale result is ignored when it arrives.
        self.preview_job = Some(jobs::spawn("Preview", ctx, move || {
            let mut img = (*pixels).clone();
            effect.apply(&mut img, sel.as_deref());
            Ok(JobOut::Preview { slot, generation, layer: Arc::new(img) })
        }));
    }

    pub fn cancel_preview(&mut self) {
        self.preview_gen += 1;
        self.preview_job = None;
        if let Some(tab) = self.tab_mut() {
            if tab.preview.take().is_some() {
                tab.display.invalidate_all();
            }
        }
    }

    pub fn undo(&mut self) {
        self.cancel_free_transform();
        let Some(tab) = self.tab_mut() else { return };
        if !matches!(tab.interaction, Interaction::None) {
            return;
        }
        if let Some(l) = tab.history.undo(&mut tab.doc) {
            tab.refresh();
            self.say(format!("Undid {l}"));
        }
    }

    pub fn redo(&mut self) {
        self.cancel_free_transform();
        let Some(tab) = self.tab_mut() else { return };
        if !matches!(tab.interaction, Interaction::None) {
            return;
        }
        if let Some(l) = tab.history.redo(&mut tab.doc) {
            tab.refresh();
            self.say(format!("Redid {l}"));
        }
    }

    // ---------- selection & clipboard ----------

    pub fn select_all(&mut self) {
        self.edit("Select all", |d| {
            d.selection = Some(Arc::new(selection::all(d.width, d.height)));
            Ok(true)
        });
    }
    pub fn deselect(&mut self) {
        self.edit("Deselect", |d| Ok(d.selection.take().is_some()));
    }
    pub fn invert_selection(&mut self) {
        self.edit("Invert selection", |d| {
            d.selection = match &d.selection {
                Some(s) => {
                    let inv = selection::invert(s);
                    if inv.as_raw().iter().all(|&v| v == 0) { None } else { Some(Arc::new(inv)) }
                }
                None => Some(Arc::new(selection::all(d.width, d.height))),
            };
            Ok(true)
        });
    }

    pub fn copy(&mut self, merged: bool) -> bool {
        let Some(tab) = self.tab() else { return false };
        let src = if merged { tab.display.composite().clone() } else { (*tab.doc.active_layer().pixels).clone() };
        let Some((img, _)) = brightwork_core::paint::copy_selection(&src, tab.doc.selection_mask()) else {
            self.error("Nothing is selected.");
            return false;
        };
        match crate::platform::copy_image(img) {
            Ok(()) => {
                self.say("Copied");
                true
            }
            Err(e) => {
                self.error(format!("Couldn't copy: {e}"));
                false
            }
        }
    }

    pub fn cut(&mut self) {
        if self.layer_locked() || !self.copy(false) {
            return;
        }
        self.edit("Cut", |d| {
            let sel = d.selection.clone();
            brightwork_core::paint::clear_selection(d.active_layer_mut().pixels_mut(), sel.as_deref());
            Ok(true)
        });
    }

    pub fn delete_selection(&mut self) {
        if self.layer_locked() {
            return;
        }
        self.edit("Delete", |d| {
            let sel = d.selection.clone();
            brightwork_core::paint::clear_selection(d.active_layer_mut().pixels_mut(), sel.as_deref());
            Ok(true)
        });
    }

    pub fn fill_selection(&mut self, primary: bool) {
        if self.layer_locked() {
            return;
        }
        let c = if primary { self.primary } else { self.secondary };
        self.edit("Fill", |d| {
            let sel = d.selection.clone();
            brightwork_core::paint::fill_selection(d.active_layer_mut().pixels_mut(), c, sel.as_deref());
            Ok(true)
        });
    }

    /// Paste an image from the clipboard as a new layer (or a new document if none is open).
    pub fn paste(&mut self, as_new_document: bool) {
        let img = crate::platform::paste_image();
        let Some(img) = img else {
            self.error("There's no picture on the clipboard.");
            return;
        };
        self.paste_image(img, as_new_document, "Pasted");
    }

    pub fn paste_image(&mut self, img: RgbaImage, as_new_document: bool, name: &str) {
        if as_new_document || self.tabs.is_empty() {
            match Document::from_image(img, name) {
                Ok(doc) => {
                    let n = self.tabs.len() + 1;
                    self.add_tab(Tab::new(doc, format!("{name} {n}"), None));
                }
                Err(e) => self.error(e.to_string()),
            }
            return;
        }
        let name = name.to_string();
        self.edit("Paste", |d| {
            let mut layer = RgbaImage::new(d.width, d.height);
            let x = (d.width as i64 - img.width() as i64) / 2;
            let y = (d.height as i64 - img.height() as i64) / 2;
            image::imageops::replace(&mut layer, &img, x.max(0), y.max(0));
            d.add_layer(Layer::new(name, layer));
            Ok(true)
        });
        if let Some(t) = self.tab() {
            if t.doc.width < 1 {
                return;
            }
        }
        self.tool = Tool::Move;
    }

    pub fn crop_to_selection(&mut self) {
        self.edit("Crop", |d| {
            let Some(r) = d.selection.as_ref().and_then(|s| selection::bounds(s)) else {
                return Err("Select an area first.".into());
            };
            transform::crop(d, r).map_err(|e| e.to_string())?;
            Ok(true)
        });
        if let Some(t) = self.tab_mut() {
            t.view.fit_pending = true;
        }
    }

    pub fn crop_to(&mut self, r: Rect) {
        self.edit("Crop", |d| {
            transform::crop(d, r).map_err(|e| e.to_string())?;
            Ok(true)
        });
        if let Some(t) = self.tab_mut() {
            t.view.fit_pending = true;
        }
    }

    // ---------- closing ----------

    pub fn close_tab(&mut self, slot: u64) {
        let Some(i) = self.tabs.iter().position(|t| t.slot == slot) else { return };
        if self.tabs[i].dirty() {
            self.current = i;
            if !self.closing.contains(&slot) {
                self.closing.push(slot);
            }
            return;
        }
        self.drop_tab(slot);
    }

    pub fn drop_tab(&mut self, slot: u64) {
        if let Some(i) = self.tabs.iter().position(|t| t.slot == slot) {
            self.tabs.remove(i);
            crate::recovery::forget(slot);
            if self.current >= self.tabs.len() {
                self.current = self.tabs.len().saturating_sub(1);
            }
        }
        self.closing.retain(|s| *s != slot);
        self.cancel_preview();
        self.dialog = self.dialog.take().filter(|d| !d.needs_document());
    }

    // ---------- per-frame bookkeeping ----------

    fn poll_jobs(&mut self, ctx: &egui::Context) {
        let mut i = 0;
        while i < self.jobs.len() {
            match self.jobs[i].poll() {
                Poll::Running => i += 1,
                Poll::Done(r) => {
                    let job = self.jobs.remove(i);
                    match r {
                        Ok(out) => self.finish(out),
                        Err(e) => self.error(format!("{}: {e}", job.label)),
                    }
                }
            }
        }
        if let Some(j) = &self.preview_job {
            if let Poll::Done(r) = j.poll() {
                self.preview_job = None;
                match r {
                    Ok(out) => self.finish(out),
                    Err(e) => self.error(e),
                }
            }
        }
        if !self.jobs.is_empty() || self.preview_job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn finish(&mut self, out: JobOut) {
        match out {
            JobOut::Opened { path, doc } => {
                let title = path.file_name().and_then(|n| n.to_str()).unwrap_or("picture").to_string();
                self.remember(&path);
                self.add_tab(Tab::new(doc, title, Some(path)));
            }
            JobOut::Edited { slot, label, before, after } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.slot == slot) {
                    let resized = (before.width, before.height) != (after.width, after.height);
                    tab.doc = after;
                    tab.commit(&label, before);
                    if resized {
                        tab.view.fit_pending = true;
                    }
                }
            }
            JobOut::Saved { slot, path, version, project } => {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.slot == slot) {
                    if project {
                        tab.project = Some(path.clone());
                        tab.title = name.clone();
                        tab.history.mark_saved_version(version);
                        crate::recovery::forget(slot);
                    } else {
                        tab.path = Some(path.clone());
                        // An export only counts as "saved" when there's nothing a flat picture would lose.
                        if tab.doc.layers.len() == 1 && tab.project.is_none() {
                            tab.history.mark_saved_version(version);
                            tab.title = name.clone();
                        }
                    }
                }
                self.remember(&path);
                self.last_dir = path.parent().map(Path::to_path_buf);
                self.say(format!("Saved {name}"));
                // finish closing if this save was for a tab waiting to close
                if self.closing.contains(&slot) && self.tabs.iter().find(|t| t.slot == slot).is_some_and(|t| !t.dirty()) {
                    self.drop_tab(slot);
                }
            }
            JobOut::Preview { slot, generation, layer } => {
                if generation == self.preview_gen && self.dialog.as_ref().is_some_and(Dialog::is_effect) {
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.slot == slot) {
                        tab.preview = Some((generation, layer));
                        tab.display.invalidate_all();
                    }
                }
            }
            JobOut::Autosaved => {}
        }
    }

    fn autosave(&mut self, ctx: &egui::Context) {
        let every = std::env::var("BRIGHTWORK_AUTOSAVE_SECS").ok().and_then(|v| v.parse().ok()).map_or(AUTOSAVE_EVERY, Duration::from_secs);
        if self.last_autosave.elapsed() < every {
            return;
        }
        self.last_autosave = Instant::now();
        for tab in &mut self.tabs {
            let v = tab.history.version();
            if tab.dirty() && tab.autosaved != v && matches!(tab.interaction, Interaction::None) {
                tab.autosaved = v;
                let (doc, slot, title) = (tab.doc.clone(), tab.slot, tab.title.clone());
                // not in self.jobs: autosave is silent and never blocks anything
                let job = jobs::spawn("Autosave", ctx, move || crate::recovery::save(slot, &title, &doc).map(|_| JobOut::Autosaved));
                drop(job);
            }
        }
    }

    fn handle_drops(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            let p = f.path().to_path_buf();
            if p.as_os_str().is_empty() {
                if let Ok(bytes) = f.bytes() {
                    match io::decode_bytes(&bytes) {
                        Ok(img) => self.paste_image(img, true, "Dropped"),
                        Err(e) => self.error(e.to_string()),
                    }
                }
            } else {
                self.open_path(ctx, p);
            }
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || ctx.egui_wants_keyboard_input() {
            return;
        }
        let cmd = Modifiers::COMMAND;
        let shift_cmd = Modifiers::COMMAND | Modifiers::SHIFT;
        let pressed = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(m, k)));
        if pressed(shift_cmd, Key::Z) || pressed(cmd, Key::Y) {
            self.redo();
        } else if pressed(cmd, Key::Z) {
            self.undo();
        }
        if pressed(cmd, Key::T) {
            self.start_free_transform(ctx);
        }
        if pressed(cmd, Key::O) {
            self.open_dialog(ctx);
        }
        if pressed(cmd, Key::N) {
            self.dialog = Some(Dialog::new_image(self.tab().map(|t| (t.doc.width, t.doc.height))));
        }
        if pressed(shift_cmd, Key::S) {
            self.save(ctx, true);
        } else if pressed(cmd, Key::S) {
            self.save(ctx, false);
        }
        if pressed(shift_cmd, Key::E) || pressed(cmd, Key::E) {
            self.export_as(ctx);
        }
        if self.tabs.is_empty() {
            if pressed(cmd, Key::V) {
                self.paste(true);
            }
            return;
        }
        if pressed(cmd, Key::W) {
            let slot = self.tabs[self.current].slot;
            self.close_tab(slot);
            return;
        }
        if pressed(cmd, Key::A) {
            self.select_all();
        }
        if pressed(cmd, Key::D) {
            self.deselect();
        }
        if pressed(shift_cmd, Key::I) {
            self.invert_selection();
        }
        if pressed(shift_cmd, Key::C) {
            self.copy(true);
        } else if pressed(cmd, Key::C) {
            self.copy(false);
        }
        if pressed(cmd, Key::X) {
            self.cut();
        }
        if pressed(shift_cmd, Key::V) {
            self.paste(true);
        } else if pressed(cmd, Key::V) {
            self.paste(false);
        }
        if pressed(shift_cmd, Key::G) {
            self.edit("Ungroup", |d| Ok(d.ungroup()));
        } else if pressed(cmd, Key::G) {
            self.edit("Group", |d| {
                d.group_picked();
                Ok(true)
            });
        }
        if pressed(cmd, Key::R) {
            self.settings.show_rulers = !self.settings.show_rulers;
        }
        if pressed(cmd, Key::J) {
            self.edit("Duplicate layer", |d| {
                d.duplicate_layer();
                Ok(true)
            });
        }
        if pressed(shift_cmd, Key::N) {
            self.edit("New layer", |d| {
                d.new_empty_layer();
                Ok(true)
            });
        }
        if pressed(cmd, Key::Num0) {
            if let Some(t) = self.tab_mut() {
                t.view.fit_pending = true;
            }
        }
        if pressed(cmd, Key::Num1) {
            if let Some(t) = self.tab_mut() {
                t.view.set_zoom(1.0, None);
            }
        }
        if pressed(cmd, Key::Plus) || pressed(cmd, Key::Equals) {
            if let Some(t) = self.tab_mut() {
                t.view.step_zoom(true, None);
            }
        }
        if pressed(cmd, Key::Minus) {
            if let Some(t) = self.tab_mut() {
                t.view.step_zoom(false, None);
            }
        }
        if pressed(Modifiers::NONE, Key::Delete) || pressed(Modifiers::NONE, Key::Backspace) {
            self.delete_selection();
        }
        // single-key tool shortcuts and brush size
        let plain = ctx.input(|i| i.modifiers.is_none());
        if plain {
            for t in Tool::ALL {
                if let Some(k) = t.key() {
                    if ctx.input(|i| i.key_pressed(k)) {
                        self.tool = t;
                    }
                }
            }
            if ctx.input(|i| i.key_pressed(Key::OpenBracket)) {
                crate::panels::change_brush_size(self, 1.0 / 1.25);
            }
            if ctx.input(|i| i.key_pressed(Key::CloseBracket)) {
                crate::panels::change_brush_size(self, 1.25);
            }
        }
    }

    fn save_prefs(&self, storage: &mut dyn eframe::Storage) {
        storage.set_string("touch_mode", if self.touch_mode { "1" } else { "0" }.into());
        storage.set_string("touch_mode_auto", if self.touch_mode_auto { "1" } else { "0" }.into());
        storage.set_string("fingers_pan", if self.settings.fingers_pan { "1" } else { "0" }.into());
        storage.set_string("rulers", if self.settings.show_rulers { "1" } else { "0" }.into());
        storage.set_string("grid", if self.settings.show_grid { "1" } else { "0" }.into());
        storage.set_string("snap", if self.settings.snap { "1" } else { "0" }.into());
        storage.set_string("grid_size", self.settings.grid_size.to_string());
        storage.set_string("recent", self.recent.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"));
        if let Some(d) = &self.last_dir {
            storage.set_string("last_dir", d.display().to_string());
        }
        storage.set_string("jpeg_quality", self.export.jpeg_quality.to_string());
    }

    pub fn set_touch_mode(&mut self, ctx: &egui::Context, on: bool, by_user: bool) {
        if by_user {
            self.touch_mode_auto = false;
        }
        if self.touch_mode != on {
            self.touch_mode = on;
            crate::panels::apply_style(ctx, on, self.compact);
        }
    }

    /// The first finger touch switches to touch mode (unless the user chose otherwise).
    fn detect_touch(&mut self, ctx: &egui::Context) {
        let mut finger = false;
        let mut pen = false;
        ctx.input(|i| {
            for e in &i.events {
                if let egui::Event::Touch { force, phase: egui::TouchPhase::Start, .. } = e {
                    // (Android gives fingers a pressure too, so there it means nothing)
                    if force.is_some_and(|f| f > 0.0) && !cfg!(target_os = "android") {
                        pen = true;
                    } else {
                        finger = true;
                    }
                }
            }
        });
        if finger && self.touch_mode_auto && !self.touch_mode {
            self.set_touch_mode(ctx, true, false);
            self.say("Touch mode is on: bigger controls, pinch to zoom, two fingers to pan. Turn it off under View.");
        }
        if pen && !self.settings.fingers_pan {
            self.settings.fingers_pan = true;
            self.say("Pen detected: the pen draws and fingers pan and zoom. Change this under View.");
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.allowed_to_close {
            let dirty: Vec<u64> = self.tabs.iter().filter(|t| t.dirty()).map(|t| t.slot).collect();
            if !dirty.is_empty() || !self.jobs.iter().all(|j| !j.label.starts_with("Saving")) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_window = true;
                for s in dirty {
                    if !self.closing.contains(&s) {
                        self.closing.push(s);
                    }
                }
            }
        }
        if self.close_window && self.closing.is_empty() && !self.jobs.iter().any(|j| j.label.starts_with("Saving")) {
            self.allowed_to_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    pub fn cancel_window_close(&mut self) {
        self.close_window = false;
        self.closing.clear();
    }

    fn title(&self) -> String {
        match self.tab() {
            Some(t) => format!("{}{} — Brightwork", if t.dirty() { "• " } else { "" }, t.title),
            None => "Brightwork".into(),
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.detect_touch(&ctx);
        self.poll_jobs(&ctx);
        self.handle_drops(&ctx);
        let sent: Vec<PathBuf> = self.incoming.as_ref().map(|rx| rx.try_iter().collect()).unwrap_or_default();
        for p in sent {
            self.open_path(&ctx, p);
        }
        self.shortcuts(&ctx);
        self.autosave(&ctx);
        self.handle_close_request(&ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(self.title()));

        self.compact = ctx.content_rect().width() < 700.0;
        if self.compact != self.styled_compact {
            self.styled_compact = self.compact;
            crate::panels::apply_style(&ctx, self.touch_mode || self.compact, self.compact);
        }
        crate::dialogs::COMPACT.store(self.compact, std::sync::atomic::Ordering::Relaxed);
        crate::dialogs::LAST_SCREEN.with(|s| s.set(ctx.content_rect().size()));
        if !self.compact {
            self.menu_sheet = false;
        }
        crate::panels::menu_bar(self, ui);
        if self.compact {
            crate::panels::compact_top_bar(self, ui);
            crate::panels::tool_strip(self, ui);
            if !self.tabs.is_empty() {
                crate::panels::compact_options(self, ui);
            }
            if self.sheet && !self.tabs.is_empty() {
                crate::panels::sheet(self, ui);
            }
        } else {
            crate::panels::top_bar(self, ui);
            crate::panels::status_bar(self, ui);
            crate::panels::tool_bar(self, ui);
            if self.show_right_panel && !self.tabs.is_empty() {
                crate::panels::right_panel(self, ui);
            }
        }
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(Color32::from_gray(38))).show(ui, |ui| {
            if self.tabs.is_empty() {
                crate::panels::welcome(self, ui);
            } else {
                if !(self.compact && self.tabs.len() == 1) {
                    crate::panels::tab_strip(self, ui);
                }
                crate::canvas::show(self, ui);
            }
        });
        crate::panels::menu_sheet(self, &ctx);
        crate::dialogs::show(self, &ctx);
        crate::dialogs::closing_prompt(self, &ctx);
        crate::panels::toast(self, &ctx);
        self.run_shot(&ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.save_prefs(storage);
    }

    /// Android's Back gesture: close the menu panel or layers panel if open, otherwise act like Escape
    /// (cancels a dialog, a transform, a crop…). It never closes the app.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.shot_input(raw);
        let mut back = false;
        raw.events.retain(|e| {
            let is_back = matches!(e, egui::Event::Key { key: egui::Key::BrowserBack, .. });
            if is_back && matches!(e, egui::Event::Key { pressed: true, .. }) {
                back = true;
            }
            !is_back
        });
        if !back {
            return;
        }
        if self.menu_sheet {
            self.menu_sheet = false;
        } else if self.sheet && self.dialog.is_none() {
            self.sheet = false;
        } else {
            for pressed in [true, false] {
                raw.events.push(egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed, repeat: false, modifiers: Default::default() });
            }
        }
    }
}
