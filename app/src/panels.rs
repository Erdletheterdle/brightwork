//! Menus, toolbars, side panels, the status bar and notifications.

use crate::app::{App, Tab};
use crate::canvas::{self, Interaction};
use crate::dialogs::{self, Dialog};
use crate::icons::{self, Action};
use crate::tools::Tool;
use brightwork_core::blend::BlendMode;
use brightwork_core::paint::GradientShape;
use brightwork_core::selection::{self, Combine};
use brightwork_core::{transform, Document};
use eframe::egui::{self, vec2, Color32, RichText, Sense};
use std::sync::Arc;

/// Bigger targets and text in touch mode; compact on a desktop with a mouse.
pub fn apply_style(ctx: &egui::Context, touch: bool, compact: bool) {
    ctx.all_styles_mut(|style| {
        let s = &mut style.spacing;
        if touch {
            s.interact_size = vec2(48.0, 44.0);
            s.button_padding = vec2(14.0, 10.0);
            s.item_spacing = vec2(10.0, 10.0);
            s.slider_width = if compact { 150.0 } else { 220.0 };
            if compact {
                s.interact_size = vec2(48.0, 48.0);
                s.button_padding = vec2(14.0, 12.0);
            }
            s.combo_height = 400.0;
            s.icon_width = 26.0;
            s.icon_width_inner = 14.0;
            s.scroll.bar_width = 18.0;
            s.scroll.floating = false;
        } else {
            s.interact_size = vec2(40.0, 22.0);
            s.button_padding = vec2(6.0, 3.0);
            s.item_spacing = vec2(8.0, 5.0);
            s.slider_width = 140.0;
            s.icon_width = 14.0;
            s.icon_width_inner = 8.0;
            s.scroll.bar_width = 10.0;
        }
        let scale = if compact { 1.32 } else if touch { 1.2 } else { 1.0 };
        use egui::{FontFamily, FontId, TextStyle};
        style.text_styles = [
            (TextStyle::Small, FontId::new(10.0 * scale, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(13.5 * scale, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(13.5 * scale, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(18.0 * scale, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(12.5 * scale, FontFamily::Monospace)),
        ]
        .into();
    });
}

fn icon_button(ui: &mut egui::Ui, action: Action, enabled: bool, tip: &str, touch: bool) -> bool {
    let side = if touch { 48.0 } else { 30.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(side, side), if enabled { Sense::click() } else { Sense::hover() });
    let visuals = ui.style().interact(&resp);
    if resp.hovered() && enabled {
        ui.painter().rect_filled(rect, 6.0, visuals.bg_fill);
    }
    let color = if enabled { visuals.fg_stroke.color } else { ui.visuals().weak_text_color() };
    icons::paint_action(ui.painter(), rect, action, color);
    resp.on_hover_text(tip).clicked() && enabled
}

thread_local! {
    /// True while the phone menu panel is drawn: submenus become sections that expand in place.
    static SHEET_MENUS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Where this frame's section headers are (a tap on one opens it; a tap elsewhere runs an item and closes the panel).
    static SHEET_HEADERS: std::cell::RefCell<Vec<egui::Rect>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A submenu: a pop-out on desktop, a section that expands in place in the phone menu panel.
pub fn submenu<R>(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui) -> R) {
    if SHEET_MENUS.get() {
        let r = egui::CollapsingHeader::new(RichText::new(label).strong().size(19.0)).id_salt(("sheet-menu", label)).show(ui, |ui| {
            ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| add(ui));
        });
        SHEET_HEADERS.with_borrow_mut(|h| h.push(r.header_response.rect));
    } else {
        ui.menu_button(label, add);
    }
}

/// Phone: the menu panel the ☰ button opens, full width under the top bar.
pub fn menu_sheet(app: &mut App, ctx: &egui::Context) {
    if !app.menu_sheet {
        return;
    }
    let screen = ctx.content_rect();
    let top = app.top_bar_bottom;
    SHEET_MENUS.set(true);
    SHEET_HEADERS.with_borrow_mut(|h| h.clear());
    let resp = egui::Window::new("menu-sheet")
        .title_bar(false)
        .resizable(false)
        .collapsible(false)
        .anchor(egui::Align2::LEFT_TOP, vec2(0.0, top))
        .frame(egui::Frame::window(&ctx.global_style()).fill(Color32::from_gray(32)).corner_radius(0))
        .fixed_size(vec2(screen.width() - 14.0, (screen.height() - top) * 0.8))
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().button_padding = vec2(16.0, 13.0);
                ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| menus(app, ui));
            });
        });
    SHEET_MENUS.set(false);
    // close on a tap that isn't on a section header (that ran an item), or a tap outside below the top bar
    let rect = resp.map(|r| r.response.rect);
    let tap = ctx.input(|i| if i.pointer.any_click() { i.pointer.interact_pos() } else { None });
    if let (Some(pos), Some(rect)) = (tap, rect) {
        let on_header = SHEET_HEADERS.with_borrow(|h| h.iter().any(|r| r.contains(pos)));
        if (rect.contains(pos) && !on_header) || (!rect.contains(pos) && pos.y > top) {
            app.menu_sheet = false;
        }
    }
}

pub fn menu_bar(app: &mut App, ui: &mut egui::Ui) {
    if app.compact {
        return; // phones get the menus under the ☰ button in the top bar
    }
    egui::Panel::top("menu").show(ui, |ui| {
        egui::MenuBar::new().ui(ui, |ui| menus(app, ui));
    });
}

/// Every menu, File to Help: the desktop menu bar, or inside the ☰ button on a phone.
pub fn menus(app: &mut App, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
            let has = !app.tabs.is_empty();
            submenu(ui, "File", |ui| {
                if ui.button("New…").clicked() {
                    app.dialog = Some(Dialog::new_image(app.tab().map(|t| (t.doc.width, t.doc.height))));
                }
                if ui.button("Open…").clicked() {
                    app.open_dialog(&ctx);
                }
                ui.add_enabled_ui(!app.recent.is_empty(), |ui| {
                    submenu(ui, "Open recent", |ui| {
                        for p in app.recent.clone() {
                            if ui.button(p.display().to_string()).clicked() {
                                app.open_path(&ctx, p);
                            }
                        }
                        ui.separator();
                        if ui.button("Clear list").clicked() {
                            app.recent.clear();
                        }
                    });
                });
                ui.separator();
                if ui.add_enabled(has, egui::Button::new("Save project").shortcut_text(ctx.format_shortcut(&cmd(egui::Key::S)))).clicked() {
                    app.save(&ctx, false);
                }
                if ui.add_enabled(has, egui::Button::new("Save project as…")).clicked() {
                    app.save(&ctx, true);
                }
                if ui.add_enabled(has, egui::Button::new("Export picture…").shortcut_text(ctx.format_shortcut(&cmd(egui::Key::E)))).clicked() {
                    app.export_as(&ctx);
                }
                ui.separator();
                if ui.add_enabled(has, egui::Button::new("Close")).clicked() {
                    let slot = app.tabs[app.current].slot;
                    app.close_tab(slot);
                }
                if ui.button("Quit").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.add_enabled_ui(has, |ui| {
                submenu(ui, "Edit", |ui| {
                    let (u, r) = app.tab().map_or((None, None), |t| (t.history.undo_label().map(str::to_string), t.history.redo_label().map(str::to_string)));
                    if ui.add_enabled(u.is_some(), egui::Button::new(format!("Undo {}", u.unwrap_or_default()))).clicked() {
                        app.undo();
                    }
                    if ui.add_enabled(r.is_some(), egui::Button::new(format!("Redo {}", r.unwrap_or_default()))).clicked() {
                        app.redo();
                    }
                    ui.separator();
                    if ui.button("Free transform (Ctrl+T)").clicked() {
                        app.start_free_transform(ui.ctx());
                    }
                    if ui.button("Content-aware fill (remove selected)").clicked() {
                        app.content_aware_fill(ui.ctx());
                    }
                    ui.separator();
                    if ui.button("Cut").clicked() {
                        app.cut();
                    }
                    if ui.button("Copy").clicked() {
                        app.copy(false);
                    }
                    if ui.button("Copy merged").clicked() {
                        app.copy(true);
                    }
                    if ui.button("Paste as new layer").clicked() {
                        app.paste(false);
                    }
                    if ui.button("Paste as new picture").clicked() {
                        app.paste(true);
                    }
                    ui.separator();
                    if ui.button("Fill with primary colour").clicked() {
                        app.fill_selection(true);
                    }
                    if ui.button("Fill with secondary colour").clicked() {
                        app.fill_selection(false);
                    }
                    if ui.button("Delete (make transparent)").clicked() {
                        app.delete_selection();
                    }
                });
                submenu(ui, "Select", |ui| {
                    if ui.button("All").clicked() {
                        app.select_all();
                    }
                    if ui.button("None").clicked() {
                        app.deselect();
                    }
                    if ui.button("Invert").clicked() {
                        app.invert_selection();
                    }
                    if ui.button("Colour range…").clicked() {
                        app.open_color_range();
                    }
                    if ui.button("From layer (opaque pixels)").clicked() {
                        app.edit("Select layer", |d| {
                            let px = d.active_layer().pixels.clone();
                            let m = image::GrayImage::from_raw(d.width, d.height, px.as_raw().chunks(4).map(|p| p[3]).collect()).unwrap();
                            d.selection = Some(Arc::new(m));
                            Ok(true)
                        });
                    }
                    ui.separator();
                    if ui.button("Feather…").clicked() {
                        app.dialog = Some(Dialog::Feather(5.0));
                    }
                    if ui.button("Grow or shrink…").clicked() {
                        app.dialog = Some(Dialog::Grow(5));
                    }
                });
                submenu(ui, "Image", |ui| {
                    if ui.button("Resize…").clicked() {
                        if let Some(t) = app.tab() {
                            app.dialog = Some(Dialog::resize(t.doc.width, t.doc.height));
                        }
                    }
                    if ui.button("Canvas size…").clicked() {
                        if let Some(t) = app.tab() {
                            app.dialog = Some(Dialog::canvas(t.doc.width, t.doc.height));
                        }
                    }
                    if ui.button("Crop to selection").clicked() {
                        app.crop_to_selection();
                    }
                    ui.separator();
                    for (label, t) in [
                        ("Rotate 90° clockwise", transform::Turn::Cw90),
                        ("Rotate 90° counter-clockwise", transform::Turn::Ccw90),
                        ("Rotate 180°", transform::Turn::Half),
                        ("Flip horizontally", transform::Turn::FlipH),
                        ("Flip vertically", transform::Turn::FlipV),
                    ] {
                        if ui.button(label).clicked() {
                            app.edit(label, |d| {
                                transform::turn(d, t);
                                Ok(true)
                            });
                            if let Some(tab) = app.tab_mut() {
                                tab.view.fit_pending = true;
                            }
                        }
                    }
                    if ui.button("Rotate or straighten…").clicked() {
                        app.dialog = Some(Dialog::Rotate { degrees: 0.0, expand: true });
                    }
                    ui.separator();
                    if ui.button("Flatten").clicked() {
                        app.edit("Flatten", |d| {
                            d.flatten();
                            Ok(true)
                        });
                    }
                });
                submenu(ui, "Layer", |ui| layer_menu(app, ui));
                submenu(ui, "Adjustments", |ui| {
                    if let Some(e) = dialogs::adjustment_menu(ui) {
                        app.open_effect(&ctx, e);
                    }
                });
                submenu(ui, "Filters", |ui| {
                    if let Some(e) = dialogs::filter_menu(ui) {
                        app.open_effect(&ctx, e);
                    }
                });
            });
            submenu(ui, "View", |ui| {
                if let Some(t) = app.tab_mut() {
                    if ui.button("Zoom in").clicked() {
                        t.view.step_zoom(true, None);
                    }
                    if ui.button("Zoom out").clicked() {
                        t.view.step_zoom(false, None);
                    }
                    if ui.button("Fit on screen").clicked() {
                        t.view.fit_pending = true;
                    }
                    if ui.button("Actual pixels (100%)").clicked() {
                        t.view.set_zoom(1.0, None);
                    }
                    ui.separator();
                }
                let mut touch = app.touch_mode;
                if ui.checkbox(&mut touch, "Touch mode (bigger controls)").changed() {
                    app.set_touch_mode(&ctx, touch, true);
                }
                ui.checkbox(&mut app.settings.fingers_pan, "Fingers pan and zoom, pen draws");
                ui.separator();
                ui.checkbox(&mut app.settings.show_rulers, "Rulers (Ctrl+R): drag out guides");
                ui.checkbox(&mut app.settings.show_grid, "Grid");
                if app.settings.show_grid {
                    ui.horizontal(|ui| {
                        ui.label("   Grid every");
                        ui.add(egui::DragValue::new(&mut app.settings.grid_size).range(2.0..=5000.0).speed(1.0).suffix(" px"));
                    });
                }
                ui.checkbox(&mut app.settings.snap, "Snap to guides, edges and grid");
                let has_guides = app.tab().is_some_and(|t| !t.doc.guides.is_empty());
                if ui.add_enabled(has_guides, egui::Button::new("Clear guides")).clicked() {
                    app.edit("Clear guides", |d| {
                        d.guides.clear();
                        Ok(true)
                    });
                }
                ui.checkbox(&mut app.show_right_panel, "Show side panel");
            });
            submenu(ui, "Help", |ui| {
                if ui.button("Touch and keyboard shortcuts").clicked() {
                    app.dialog = Some(Dialog::Help);
                }
                if ui.button("About Brightwork").clicked() {
                    app.dialog = Some(Dialog::About);
                }
            });
}

fn cmd(k: egui::Key) -> egui::KeyboardShortcut {
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, k)
}

fn layer_menu(app: &mut App, ui: &mut egui::Ui) {
    let simple: [(&str, fn(&mut Document) -> bool); 6] = [
        ("New layer", |d| {
            d.new_empty_layer();
            true
        }),
        ("Duplicate layer", |d| {
            d.duplicate_layer();
            true
        }),
        ("Delete layer", |d| d.delete_picked()),
        ("Merge down", |d| d.merge_down()),
        ("Move up", |d| d.move_layer(true)),
        ("Move down", |d| d.move_layer(false)),
    ];
    for (label, f) in simple {
        if ui.button(label).clicked() {
            app.edit(label, |d| Ok(f(d)));
        }
    }
    submenu(ui, "New adjustment layer", |ui| {
        if let Some(a) = crate::dialogs::adjustment_layer_menu(ui) {
            app.add_adjustment_layer(a);
        }
    });
    let (clip, is_adj) = app.tab().map_or((false, false), |t| (t.doc.active_layer().clip, t.doc.active_layer().is_adjustment()));
    let is_group = app.tab().is_some_and(|t| t.doc.active_layer().is_group);
    if !is_group && ui.button(if clip { "Release clipping mask" } else { "Clip to layer below" }).clicked() {
        app.edit("Clipping mask", |d| {
            let l = d.active_layer_mut();
            l.clip = !l.clip;
            Ok(true)
        });
    }
    if is_adj && ui.button("Edit adjustment…").clicked() {
        app.edit_adjustment_layer();
    }
    if ui.button("New group").clicked() {
        app.edit("New group", |d| {
            d.new_group();
            Ok(true)
        });
    }
    let several = app.tab().map_or(1, |t| t.doc.picks().len());
    if ui.button(if several > 1 { format!("Group {several} layers (Ctrl+G)") } else { "Group layer (Ctrl+G)".into() }).clicked() {
        app.edit("Group", |d| {
            d.group_picked();
            Ok(true)
        });
    }
    let is_shape = app.tab().is_some_and(|t| t.doc.active_layer().vector.is_some());
    if is_shape {
        submenu(ui, "Combine shapes", |ui| {
            ui.label(RichText::new("Uses this layer's shapes, or this shape and the shape layer below it").weak());
            for op in brightwork_core::vector::BoolOp::ALL {
                if ui.button(op.name()).clicked() {
                    app.combine_shapes(op);
                    ui.close();
                }
            }
        });
    }
    submenu(ui, "Align and space out", |ui| {
        ui.label(RichText::new("Lines up with the selection, or the canvas").weak());
        for to in transform::AlignTo::ALL {
            if ui.button(to.name()).clicked() {
                app.align(to);
                ui.close();
            }
        }
        ui.separator();
        ui.label(RichText::new("The layers in this group").weak());
        if ui.button("Space out evenly across").clicked() {
            app.distribute(true);
            ui.close();
        }
        if ui.button("Space out evenly up and down").clicked() {
            app.distribute(false);
            ui.close();
        }
    });
    if is_group && ui.button("Ungroup (Ctrl+Shift+G)").clicked() {
        app.edit("Ungroup", |d| Ok(d.ungroup()));
    }
    if !is_adj && !is_group && ui.button("Layer style… (shadow, glow, outline)").clicked() {
        app.open_layer_style();
    }
    let is_text = app.tab().is_some_and(|t| t.doc.active_layer().text.is_some());
    if is_text && ui.button("Edit text…").clicked() {
        app.edit_text_layer();
    }
    if is_text && ui.button("Convert text to shapes").on_hover_text("Reshape the letters with the Pen tool (the words stop being editable text)").clicked() {
        app.text_to_shapes();
    }
    ui.separator();
    for (label, t) in [("Flip layer horizontally", transform::Turn::FlipH), ("Flip layer vertically", transform::Turn::FlipV), ("Rotate layer 180°", transform::Turn::Half)] {
        // a group turns everything inside it
        if ui.button(label).clicked() && !(if is_group { app.block_locked() } else { app.layer_locked() }) {
            app.edit(label, |d| {
                transform::turn_layer(d, t);
                Ok(true)
            });
        }
    }
    if is_group {
        return; // (masks belong to the layers inside a group)
    }
    ui.separator();
    if ui.button("Mask from selection").clicked() {
        app.edit("Add layer mask", |d| {
            let m = d.selection.clone().unwrap_or_else(|| Arc::new(selection::all(d.width, d.height)));
            let l = d.active_layer_mut();
            l.mask = Some(m);
            l.mask_enabled = true;
            Ok(true)
        });
    }
    let has_mask = app.tab().is_some_and(|t| t.doc.active_layer().mask.is_some());
    if ui.add_enabled(has_mask, egui::Button::new("Invert mask")).clicked() {
        app.edit("Invert mask", |d| {
            let l = d.active_layer_mut();
            l.mask = l.mask.as_ref().map(|m| Arc::new(selection::invert(m)));
            Ok(true)
        });
    }
    if ui.add_enabled(has_mask && !is_adj, egui::Button::new("Apply mask")).clicked() {
        app.edit("Apply mask", |d| {
            let l = d.active_layer_mut();
            if let Some(m) = l.mask.take() {
                for (p, v) in l.pixels_mut().pixels_mut().zip(m.as_raw()) {
                    p.0[3] = ((p.0[3] as u32 * *v as u32) / 255) as u8;
                }
            }
            Ok(true)
        });
    }
    if ui.add_enabled(has_mask, egui::Button::new("Delete mask")).clicked() {
        app.edit("Delete mask", |d| Ok(d.active_layer_mut().mask.take().is_some()));
    }
    if ui.add_enabled(has_mask, egui::Button::new("Selection from mask")).clicked() {
        app.edit("Select mask", |d| {
            d.selection = d.active_layer().mask.clone();
            Ok(true)
        });
    }
}

/// A drawn icon for an align button: two bars lined up against an edge or centre line.
fn align_icon(ui: &mut egui::Ui, to: transform::AlignTo, side: f32) -> egui::Response {
    use transform::AlignTo as A;
    let (r, resp) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    let v = if resp.hovered() { ui.visuals().widgets.hovered } else { ui.visuals().widgets.inactive };
    ui.painter().rect_filled(r, 4.0, v.weak_bg_fill);
    let c = v.fg_stroke.color;
    let s = side * 0.6;
    let b = egui::Rect::from_center_size(r.center(), vec2(s, s));
    let bar = s * 0.22;
    let (long, short) = (s * 0.9, s * 0.5);
    let horizontal = matches!(to, A::Left | A::HCentre | A::Right);
    let line = egui::Stroke::new(1.5, ui.visuals().selection.stroke.color);
    for (k, len) in [(0.3, long), (0.7, short)] {
        let rect = if horizontal {
            let y = b.top() + s * k;
            let x0 = match to {
                A::Left => b.left(),
                A::Right => b.right() - len,
                _ => b.center().x - len / 2.0,
            };
            egui::Rect::from_min_size(egui::pos2(x0, y - bar / 2.0), vec2(len, bar))
        } else {
            let x = b.left() + s * k;
            let y0 = match to {
                A::Top => b.top(),
                A::Bottom => b.bottom() - len,
                _ => b.center().y - len / 2.0,
            };
            egui::Rect::from_min_size(egui::pos2(x - bar / 2.0, y0), vec2(bar, len))
        };
        ui.painter().rect_filled(rect, 1.0, c);
    }
    match to {
        A::Left => ui.painter().vline(b.left(), r.y_range().shrink(3.0), line),
        A::HCentre => ui.painter().vline(b.center().x, r.y_range().shrink(3.0), line),
        A::Right => ui.painter().vline(b.right(), r.y_range().shrink(3.0), line),
        A::Top => ui.painter().hline(r.x_range().shrink(3.0), b.top(), line),
        A::VCentre => ui.painter().hline(r.x_range().shrink(3.0), b.center().y, line),
        A::Bottom => ui.painter().hline(r.x_range().shrink(3.0), b.bottom(), line),
    };
    resp
}

fn align_buttons(app: &mut App, ui: &mut egui::Ui) {
    let side = if app.compact { 40.0 } else if app.touch_mode { 44.0 } else { 26.0 };
    for to in transform::AlignTo::ALL {
        if align_icon(ui, to, side).on_hover_text(to.name()).clicked() {
            app.align(to);
        }
    }
}

pub fn change_brush_size(app: &mut App, factor: f32) {
    let b = match app.tool {
        Tool::Eraser => &mut app.settings.eraser,
        Tool::Clone => &mut app.settings.clone,
        _ => &mut app.settings.brush,
    };
    b.size = (b.size * factor).clamp(1.0, 2000.0).round();
}

/// The bar under the menu: file and undo buttons, zoom, then the current tool's options.
pub fn top_bar(app: &mut App, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    let touch = app.touch_mode;
    egui::Panel::top("options").show(ui, |ui| {
        // one row; when it doesn't fit it scrolls sideways (drag with a finger, or shift+wheel)
        egui::ScrollArea::horizontal().scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| ui.horizontal(|ui| {
            if icon_button(ui, Action::Open, true, "Open (Ctrl+O)", touch) {
                app.open_dialog(&ctx);
            }
            let has = !app.tabs.is_empty();
            if icon_button(ui, Action::Save, has, "Save project (Ctrl+S)", touch) {
                app.save(&ctx, false);
            }
            ui.separator();
            let (cu, cr) = app.tab().map_or((false, false), |t| (t.history.can_undo(), t.history.can_redo()));
            if icon_button(ui, Action::Undo, cu, "Undo (Ctrl+Z, or tap with two fingers)", touch) {
                app.undo();
            }
            if icon_button(ui, Action::Redo, cr, "Redo (Ctrl+Y, or tap with three fingers)", touch) {
                app.redo();
            }
            ui.separator();
            if let Some(t) = app.tab_mut() {
                if icon_button(ui, Action::ZoomOut, true, "Zoom out", touch) {
                    t.view.step_zoom(false, None);
                }
                let pct = format!("{:.0}%", t.view.zoom * 100.0);
                if ui.add(egui::Button::new(pct).min_size(vec2(if touch { 70.0 } else { 52.0 }, 0.0))).on_hover_text("Show actual pixels (100%)").clicked() {
                    t.view.set_zoom(1.0, None);
                }
                if icon_button(ui, Action::ZoomIn, true, "Zoom in", touch) {
                    t.view.step_zoom(true, None);
                }
                if icon_button(ui, Action::Fit, true, "Fit on screen (Ctrl+0)", touch) {
                    t.view.fit_pending = true;
                }
                ui.separator();
            }
            if has {
                tool_options(app, ui);
            }
        }));
    });
}

fn brush_sliders(ui: &mut egui::Ui, b: &mut brightwork_core::paint::Brush) {
    ui.label("Size");
    ui.add(egui::Slider::new(&mut b.size, 1.0..=1000.0).logarithmic(true).suffix(" px").integer());
    ui.label("Hardness");
    ui.add(egui::Slider::new(&mut b.hardness, 0.0..=1.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
    ui.label("Opacity");
    ui.add(egui::Slider::new(&mut b.opacity, 0.01..=1.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
    ui.label("Flow");
    ui.add(egui::Slider::new(&mut b.flow, 0.01..=1.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
    ui.menu_button("Pen", |ui| {
        ui.checkbox(&mut b.pressure_size, "Pressure changes size");
        ui.checkbox(&mut b.pressure_opacity, "Pressure changes opacity");
        ui.label("Spacing");
        ui.add(egui::Slider::new(&mut b.spacing, 0.02..=1.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
    });
}

fn select_mode(ui: &mut egui::Ui, mode: &mut Combine) {
    for m in Combine::ALL {
        ui.selectable_value(mode, m, m.name());
    }
}

fn tool_options(app: &mut App, ui: &mut egui::Ui) {
    if app.transforming() {
        crate::freetransform::options(app, ui);
        return;
    }
    // (on a phone the Move row needs the room for its buttons; the tool grid shows which tool it is)
    if !(app.compact && app.tool == Tool::Move) {
        ui.label(RichText::new(app.tool.name()).strong());
    }
    if app.tool == Tool::Pen {
        crate::pen::options(app, ui);
        return;
    }
    let s = &mut app.settings;
    match app.tool {
        Tool::Brush => brush_sliders(ui, &mut s.brush),
        Tool::Eraser => brush_sliders(ui, &mut s.eraser),
        Tool::Shape => {
            use brightwork_core::shapes::ShapeKind as K;
            let choices = [
                ("Rectangle", K::Rectangle),
                ("Rounded", K::RoundedRectangle { radius: 40.0 }),
                ("Ellipse", K::Ellipse),
                ("Line", K::Line),
                ("Arrow", K::Arrow { head: 40.0 }),
                ("Polygon", K::Polygon { sides: 6 }),
                ("Star", K::Star { points: 5, inner: 0.45 }),
            ];
            let current = choices.iter().find(|(_, k)| std::mem::discriminant(k) == std::mem::discriminant(&s.shape)).map_or("Shape", |c| c.0);
            egui::ComboBox::from_id_salt("shape").selected_text(current).show_ui(ui, |ui| {
                for (n, k) in choices {
                    if ui.selectable_label(std::mem::discriminant(&k) == std::mem::discriminant(&s.shape), n).clicked() {
                        s.shape = k;
                    }
                }
            });
            match &mut s.shape {
                K::RoundedRectangle { radius } => {
                    ui.label("Corners");
                    ui.add(egui::Slider::new(radius, 1.0..=500.0).logarithmic(true).suffix(" px"));
                }
                K::Arrow { head } => {
                    ui.label("Head");
                    ui.add(egui::Slider::new(head, 4.0..=400.0).logarithmic(true).suffix(" px"));
                }
                K::Polygon { sides } => {
                    ui.label("Sides");
                    ui.add(egui::Slider::new(sides, 3..=24));
                }
                K::Star { points, inner } => {
                    ui.label("Points");
                    ui.add(egui::Slider::new(points, 3..=24));
                    ui.label("Depth");
                    ui.add(egui::Slider::new(inner, 0.1..=0.9));
                }
                _ => {}
            }
            if !matches!(s.shape, K::Line | K::Arrow { .. }) {
                ui.checkbox(&mut s.shape_fill, "Fill (primary)");
                ui.checkbox(&mut s.shape_stroke, "Outline (secondary)");
            }
            ui.label("Width");
            ui.add(egui::Slider::new(&mut s.shape_stroke_width, 1.0..=200.0).logarithmic(true).suffix(" px"));
        }
        Tool::Heal => {
            ui.label("Size");
            ui.add(egui::Slider::new(&mut s.heal_size, 2.0..=500.0).logarithmic(true).suffix(" px"));
            ui.label(RichText::new("Paint over a blemish; it's replaced from its surroundings when you lift.").weak());
        }
        Tool::Retouch => {
            use brightwork_core::retouch::{Range, RetouchKind};
            egui::ComboBox::from_id_salt("retouch-mode").selected_text(s.retouch_mode.name()).show_ui(ui, |ui| {
                for m in crate::tools::RetouchMode::ALL {
                    ui.selectable_value(&mut s.retouch_mode, m, m.name());
                }
            });
            ui.label("Size");
            ui.add(egui::Slider::new(&mut s.retouch_size, 2.0..=1000.0).logarithmic(true).suffix(" px"));
            ui.label("Hardness");
            let mut h = s.retouch_hardness * 100.0;
            if ui.add(egui::Slider::new(&mut h, 0.0..=100.0).suffix("%").integer()).changed() {
                s.retouch_hardness = h / 100.0;
            }
            let pct = |ui: &mut egui::Ui, label: &str, v: &mut f32| {
                ui.label(label);
                let mut x = *v * 100.0;
                if ui.add(egui::Slider::new(&mut x, 1.0..=100.0).suffix("%").integer()).changed() {
                    *v = x / 100.0;
                }
            };
            match &mut s.retouch[s.retouch_mode as usize] {
                RetouchKind::Dodge { range, exposure } | RetouchKind::Burn { range, exposure } => {
                    egui::ComboBox::from_id_salt("range").selected_text(format!("{range:?}")).show_ui(ui, |ui| {
                        for r in [Range::Shadows, Range::Midtones, Range::Highlights] {
                            ui.selectable_value(range, r, format!("{r:?}"));
                        }
                    });
                    pct(ui, "Exposure", exposure);
                }
                RetouchKind::Sponge { saturate, amount } => {
                    ui.selectable_value(saturate, false, "Desaturate");
                    ui.selectable_value(saturate, true, "Saturate");
                    pct(ui, "Amount", amount);
                }
                RetouchKind::Smudge { strength } | RetouchKind::Blur { strength } | RetouchKind::Sharpen { strength } => pct(ui, "Strength", strength),
                RetouchKind::SpotHeal => {}
            }
        }
        Tool::Clone => {
            if ui.selectable_label(s.clone_pick_source, "Set source").on_hover_text("Then tap the spot to copy from (or Alt+click)").clicked() {
                s.clone_pick_source = !s.clone_pick_source;
            }
            brush_sliders(ui, &mut s.clone);
        }
        Tool::RectSelect | Tool::EllipseSelect | Tool::Lasso => {
            select_mode(ui, &mut s.select_mode);
            ui.label("Feather");
            ui.add(egui::Slider::new(&mut s.feather, 0.0..=100.0).suffix(" px"));
        }
        Tool::MagicWand => {
            select_mode(ui, &mut s.select_mode);
            ui.label("Tolerance");
            ui.add(egui::Slider::new(&mut s.wand_tolerance, 0..=255));
            ui.checkbox(&mut s.wand_contiguous, "Connected only");
        }
        Tool::Fill => {
            ui.label("Tolerance");
            ui.add(egui::Slider::new(&mut s.fill_tolerance, 0..=255));
            ui.checkbox(&mut s.fill_contiguous, "Connected only");
            ui.checkbox(&mut s.fill_all_layers, "Look at all layers");
        }
        Tool::Gradient => {
            for (shape, n) in [(GradientShape::Linear, "Linear"), (GradientShape::Radial, "Radial"), (GradientShape::Reflected, "Reflected")] {
                ui.selectable_value(&mut s.gradient, shape, n);
            }
            ui.checkbox(&mut s.gradient_to_transparent, "To transparent");
        }
        Tool::Eyedropper => {
            ui.label("Sample");
            egui::ComboBox::from_id_salt("pick").selected_text(match s.pick_radius {
                0 => "1 pixel",
                1 => "3×3 average",
                2 => "5×5 average",
                _ => "11×11 average",
            }).show_ui(ui, |ui| {
                ui.selectable_value(&mut s.pick_radius, 0, "1 pixel");
                ui.selectable_value(&mut s.pick_radius, 1, "3×3 average");
                ui.selectable_value(&mut s.pick_radius, 2, "5×5 average");
                ui.selectable_value(&mut s.pick_radius, 5, "11×11 average");
            });
            ui.checkbox(&mut s.pick_all_layers, "All layers");
        }
        Tool::Crop => {
            egui::ComboBox::from_id_salt("ratio").selected_text(match s.crop_ratio {
                None => "Free".to_string(),
                Some((a, b)) => format!("{a}:{b}"),
            }).show_ui(ui, |ui| {
                ui.selectable_value(&mut s.crop_ratio, None, "Free");
                for r in [(1.0, 1.0), (4.0, 3.0), (3.0, 2.0), (16.0, 9.0), (5.0, 4.0), (3.0, 4.0), (2.0, 3.0), (9.0, 16.0)] {
                    ui.selectable_value(&mut s.crop_ratio, Some(r), format!("{}:{}", r.0, r.1));
                }
            });
            let active = app.tab().is_some_and(|t| matches!(t.interaction, Interaction::Crop { .. }));
            if ui.add_enabled(active, egui::Button::new(RichText::new("✔ Apply crop").strong())).clicked() {
                canvas::apply_crop(app);
            }
            if ui.add_enabled(active, egui::Button::new("Cancel")).clicked() {
                if let Some(t) = app.tab_mut() {
                    t.interaction = Interaction::None;
                }
            }
        }
        Tool::Text => {
            ui.label("Tap the picture where the text should go.");
        }
        Tool::Move => {
            // (on a phone the row only has room for the buttons)
            if !app.compact {
                let several = app.tab().is_some_and(|t| t.doc.picks().len() > 1);
                let has_sel = app.tab().is_some_and(|t| t.doc.selection.is_some());
                // (fixed widths, so the buttons don't jump around as the wording changes)
                let h = ui.spacing().interact_size.y;
                ui.add_sized([210.0, h], egui::Label::new(if several { "Drag to move the picked layers." } else { "Drag to move the active layer." }));
                ui.separator();
                ui.add_sized([190.0, h], egui::Label::new(if has_sel { "Line up with the selection:" } else if several { "Line them up with each other:" } else { "Line up with the canvas:" }));
            }
            align_buttons(app, ui);
        }
        Tool::Pen => {}
        Tool::Hand => {
            ui.label("Drag to pan. Pinch or scroll to zoom.");
        }
    }
}

pub fn tool_bar(app: &mut App, ui: &mut egui::Ui) {
    let touch = app.touch_mode;
    // Size the buttons so tools, colours and swatches fit the window height:
    // 7 rows of tools, two colour wells, a button row and 4 rows of swatches ≈ 12 × side, plus spacing.
    let gaps = ui.spacing().item_spacing.y * 6.0 + 60.0;
    let fit = (ui.available_height() - gaps) / 13.6;
    let side = (if touch { 56.0_f32 } else { 34.0 }).min(fit).max(28.0).round();
    // fixed small margins so the width is exactly two buttons wide, whatever the touch style's spacing is
    let frame = egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::same(6));
    egui::Panel::left("tools").resizable(false).frame(frame).exact_size(side * 2.0 + 4.0 + 12.0 + 6.0).show(ui, |ui| {
        // the scroll bar floats over the edge instead of taking width (only shown when the window is very short)
        ui.spacing_mut().scroll = egui::style::ScrollStyle::floating();
        ui.add_space(6.0)
;
        egui::ScrollArea::vertical().scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded).show(ui, |ui| {
            egui::Grid::new(("toolgrid", side as i32)).spacing(vec2(4.0, 4.0)).min_col_width(side).min_row_height(side).show(ui, |ui| {
                for (i, t) in Tool::ALL.iter().enumerate() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(side, side), Sense::click());
                    let selected = app.tool == *t;
                    let vis = ui.style().interact_selectable(&resp, selected);
                    if selected || resp.hovered() {
                        ui.painter().rect_filled(rect, 6.0, if selected { ui.visuals().selection.bg_fill } else { vis.bg_fill });
                    }
                    let color = if selected { ui.visuals().selection.stroke.color } else { vis.fg_stroke.color };
                    icons::paint_tool(ui.painter(), rect, *t, color);
                    let tip = match t.key() {
                        Some(k) => format!("{} ({})", t.name(), k.name()),
                        None => t.name().to_string(),
                    };
                    if resp.on_hover_text(tip).clicked() && app.tool != *t {
                        if let Some(tab) = app.tab_mut() {
                            canvas::cancel_interaction(tab);
                        }
                        app.tool = *t;
                    }
                    if i % 2 == 1 {
                        ui.end_row();
                    }
                }
            });
            ui.add_space(10.0);
            colors(app, ui, side);
        });
    });
}

/// Phone layout, top: ☰ menu, open, undo/redo, the picture's name, fit and export.
pub fn compact_top_bar(app: &mut App, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    let r = egui::Panel::top("options").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let (rect, resp) = ui.allocate_exact_size(vec2(52.0, 48.0), Sense::click());
            if app.menu_sheet {
                ui.painter().rect_filled(rect, 8.0, ui.visuals().selection.bg_fill);
            }
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "☰", egui::FontId::proportional(30.0), ui.visuals().strong_text_color());
            if resp.clicked() {
                app.menu_sheet = !app.menu_sheet;
            }
            if icon_button(ui, Action::Open, true, "Open", true) {
                app.menu_sheet = false;
                app.open_dialog(&ctx);
            }
            let (cu, cr) = app.tab().map_or((false, false), |t| (t.history.can_undo(), t.history.can_redo()));
            if icon_button(ui, Action::Undo, cu, "Undo", true) {
                app.undo();
            }
            if icon_button(ui, Action::Redo, cr, "Redo", true) {
                app.redo();
            }
            let has = !app.tabs.is_empty();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if has && ui.add(egui::Button::new(RichText::new("Export").strong()).min_size(vec2(76.0, 46.0))).clicked() {
                    app.menu_sheet = false;
                    app.export_as(&ctx);
                }
                if has {
                    // layers panel toggle: three stacked sheets
                    let (rect, resp) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::click());
                    let on = app.sheet;
                    if on {
                        ui.painter().rect_filled(rect, 8.0, ui.visuals().selection.bg_fill);
                    }
                    let c = if on { ui.visuals().selection.stroke.color } else { ui.visuals().text_color() };
                    for k in 0..3 {
                        let y = rect.center().y + 8.0 - k as f32 * 8.0;
                        let r = egui::Rect::from_center_size(egui::pos2(rect.center().x, y), vec2(26.0, 9.0));
                        ui.painter().rect_filled(r, 2.0, if on { ui.visuals().selection.bg_fill } else { ui.visuals().panel_fill });
                        ui.painter().rect_stroke(r, 2.0, egui::Stroke::new(1.8, c), egui::StrokeKind::Middle);
                    }
                    if resp.clicked() {
                        app.sheet = !app.sheet;
                    }
                }
                if let Some(t) = app.tab_mut() {
                    if icon_button(ui, Action::Fit, true, "Fit on screen", true) {
                        t.view.fit_pending = true;
                    }
                }
            });
        });
    });
    app.top_bar_bottom = r.response.rect.bottom();
}

/// Phone layout: the current tool's settings in their own row above the tools.
pub fn compact_options(app: &mut App, ui: &mut egui::Ui) {
    egui::Panel::bottom("tooloptions").show(ui, |ui| {
        egui::ScrollArea::horizontal().scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
            ui.horizontal(|ui| {
                // the colour lives here on a phone (the tool grid is full)
                ui.spacing_mut().interact_size = vec2(40.0, 40.0);
                ui.color_edit_button_srgba_unmultiplied(&mut app.primary);
                tool_options(app, ui);
            });
        });
    });
}

/// Phone layout, bottom: every tool in two rows (no hidden scrolling), the colour, and the Layers button.
pub fn tool_strip(app: &mut App, ui: &mut egui::Ui) {
    const COLS: usize = 9;
    let gap = 3.0;
    let width = ui.ctx().content_rect().width() - 12.0;
    let side = ((width - gap * (COLS as f32 - 1.0)) / COLS as f32).min(60.0).floor();
    let rows = Tool::ALL.len().div_ceil(COLS);
    let frame = egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(6, 6));
    egui::Panel::bottom("tools").resizable(false).frame(frame).exact_size(side * rows as f32 + gap * (rows as f32 - 1.0) + 12.0).show(ui, |ui| {
        ui.spacing_mut().item_spacing = vec2(gap, gap);
        egui::Grid::new(("toolstrip", side as i32)).spacing(vec2(gap, gap)).min_col_width(side).min_row_height(side).show(ui, |ui| {
            let n = Tool::ALL.len();
            for i in 0..COLS * rows {
                if i < n {
                    let t = Tool::ALL[i];
                    let (rect, resp) = ui.allocate_exact_size(vec2(side, side), Sense::click());
                    let selected = app.tool == t;
                    let vis = ui.style().interact_selectable(&resp, selected);
                    if selected {
                        ui.painter().rect_filled(rect, 8.0, ui.visuals().selection.bg_fill);
                    }
                    let color = if selected { ui.visuals().selection.stroke.color } else { vis.fg_stroke.color };
                    icons::paint_tool(ui.painter(), rect.shrink(side * 0.1), t, color);
                    if resp.clicked() && app.tool != t {
                        if let Some(tab) = app.tab_mut() {
                            canvas::cancel_interaction(tab);
                        }
                        app.tool = t;
                    }
                } else {
                    ui.allocate_exact_size(vec2(side, side), Sense::hover());
                }
                if i % COLS == COLS - 1 {
                    ui.end_row();
                }
            }
        });
    });
}

/// Phone layout: layers, history and colour swatches in a sheet above the tools.
pub fn sheet(app: &mut App, ui: &mut egui::Ui) {
    let h = (ui.ctx().content_rect().height() * 0.42).max(240.0);
    egui::Panel::bottom("sheet").resizable(false).exact_size(h).show(ui, |ui| {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::CollapsingHeader::new(RichText::new("Layers").strong()).default_open(true).show(ui, |ui| layers(app, ui));
            egui::CollapsingHeader::new(RichText::new("Colours").strong()).default_open(false).show(ui, |ui| colors(app, ui, 64.0));
            egui::CollapsingHeader::new(RichText::new("History").strong()).default_open(false).show(ui, |ui| history(app, ui));
        });
    });
}

fn colors(app: &mut App, ui: &mut egui::Ui, side: f32) {
    // primary and secondary side by side, then swap / black-and-white under them
    ui.spacing_mut().interact_size = vec2(side - 4.0, side * 0.75);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.color_edit_button_srgba_unmultiplied(&mut app.primary).on_hover_text("Primary colour (brush, fill, text)");
        ui.color_edit_button_srgba_unmultiplied(&mut app.secondary).on_hover_text("Secondary colour (gradient end, canvas fill)");
    });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        // drawn by hand: the touch style's minimum button size would make these wider than the column
        let size = vec2(side - 2.0, side * 0.6);
        let small = |ui: &mut egui::Ui, glyph: &str, tip: &str| {
            let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
            let v = ui.style().interact(&resp);
            ui.painter().rect_filled(rect, 4.0, v.bg_fill);
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, glyph, egui::FontId::proportional(size.y * 0.55), v.text_color());
            resp.on_hover_text(tip).clicked()
        };
        if small(ui, "⇅", "Swap colours") {
            std::mem::swap(&mut app.primary, &mut app.secondary);
        }
        if small(ui, "◐", "Black and white") {
            app.primary = [0, 0, 0, 255];
            app.secondary = [255, 255, 255, 255];
        }
    });
    ui.add_space(4.0);
    // quick swatches: big targets for fingers
    let swatches: [[u8; 4]; 12] = [
        [0, 0, 0, 255],
        [255, 255, 255, 255],
        [128, 128, 128, 255],
        [220, 40, 40, 255],
        [245, 140, 30, 255],
        [250, 215, 50, 255],
        [70, 180, 70, 255],
        [40, 170, 200, 255],
        [40, 90, 220, 255],
        [140, 60, 200, 255],
        [230, 90, 160, 255],
        [120, 75, 40, 255],
    ];
    let cell = (side * 2.0 - 6.0) / 3.0;
    egui::Grid::new(("swatches", side as i32)).spacing(vec2(3.0, 3.0)).min_col_width(cell).show(ui, |ui| {
        for (i, c) in swatches.iter().enumerate() {
            let (rect, resp) = ui.allocate_exact_size(vec2(cell, cell), Sense::click());
            ui.painter().rect_filled(rect, 3.0, Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]));
            if resp.hovered() {
                ui.painter().rect_stroke(rect, 3.0, egui::Stroke::new(2.0, Color32::WHITE), egui::StrokeKind::Inside);
            }
            if resp.clicked() {
                app.primary = *c;
            }
            if resp.secondary_clicked() || resp.long_touched() {
                app.secondary = *c;
            }
            if i % 3 == 2 {
                ui.end_row();
            }
        }
    });
}

pub fn right_panel(app: &mut App, ui: &mut egui::Ui) {
    let width = if app.touch_mode { 330.0 } else { 260.0 };
    egui::Panel::right("side").resizable(true).default_size(width).show(ui, |ui| {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::CollapsingHeader::new(RichText::new("Layers").strong()).default_open(true).show(ui, |ui| layers(app, ui));
            egui::CollapsingHeader::new(RichText::new("History").strong()).default_open(true).show(ui, |ui| history(app, ui));
            egui::CollapsingHeader::new(RichText::new("Histogram").strong()).default_open(false).show(ui, |ui| histogram(app, ui));
        });
    });
}

fn layers(app: &mut App, ui: &mut egui::Ui) {
    let touch = app.touch_mode;
    let pick_many = app.pick_many;
    let mods = ui.input(|i| i.modifiers);
    let Some(tab) = app.tabs.get_mut(app.current) else { return };
    let row_h = if touch { 48.0 } else { 26.0 };
    let mut action: Option<Box<dyn FnOnce(&mut Tab)>> = None;
    // drag to reorder: the row being dragged (by its handle), and every row's place on screen
    let drag_id = egui::Id::new("layer-drag");
    let dragging: Option<usize> = ui.data(|d| d.get_temp(drag_id));
    let mut rows: Vec<(usize, egui::Rect, bool, bool)> = vec![];
    for i in (0..tab.doc.layers.len()).rev() {
        if tab.doc.folded_away(i) {
            continue;
        }
        let depth = tab.doc.depth(i);
        let active = tab.doc.is_picked(i);
        let layer = &tab.doc.layers[i];
        let (is_group, collapsed) = (layer.is_group, layer.collapsed);
        let (visible, locked, name, has_mask, is_adj, clip, fx) = (layer.visible, layer.locked, layer.name.clone(), layer.mask.is_some(), layer.is_adjustment(), layer.clip, layer.has_effects());
        let is_vec = layer.vector.is_some();
        let is_text = layer.text.is_some();
        let row = ui.horizontal(|ui| {
            ui.set_min_height(row_h);
            if ui.add(egui::Button::new(if visible { "👁" } else { "–" }).min_size(vec2(row_h, row_h)).selected(visible)).on_hover_text("Show or hide").clicked() {
                action = Some(Box::new(move |t: &mut Tab| {
                    let before = t.doc.clone();
                    t.doc.layers[i].visible = !visible;
                    t.commit(if visible { "Hide layer" } else { "Show layer" }, before);
                }));
            }
            if ui.add(egui::Button::new(if locked { "🔒" } else { "🔓" }).min_size(vec2(row_h, row_h)).selected(locked)).on_hover_text("Lock or unlock").clicked() {
                action = Some(Box::new(move |t: &mut Tab| {
                    let before = t.doc.clone();
                    t.doc.layers[i].locked = !locked;
                    t.commit(if locked { "Unlock layer" } else { "Lock layer" }, before);
                }));
            }
            if depth > 0 {
                // indent, with a guide line showing which group it's in
                let step = if touch { 22.0 } else { 16.0 };
                let (r, _) = ui.allocate_exact_size(vec2(depth as f32 * step, row_h), Sense::hover());
                ui.painter().vline(r.right() - step * 0.5, r.y_range(), egui::Stroke::new(1.5, ui.visuals().weak_text_color()));
            }
            if is_group {
                // fold arrow: drawn so it's a big enough target
                let (r, resp) = ui.allocate_exact_size(vec2(row_h * 0.7, row_h), Sense::click());
                // a drawn triangle: ▸ folded, ▾ open
                let c = r.center();
                let k = row_h * 0.16;
                let pts = if collapsed { vec![c + vec2(-k * 0.7, -k), c + vec2(k, 0.0), c + vec2(-k * 0.7, k)] } else { vec![c + vec2(-k, -k * 0.7), c + vec2(k, -k * 0.7), c + vec2(0.0, k)] };
                ui.painter().add(egui::Shape::convex_polygon(pts, ui.visuals().text_color(), egui::Stroke::NONE));
                if resp.on_hover_text(if collapsed { "Open the group" } else { "Fold the group" }).clicked() {
                    tab.doc.layers[i].collapsed = !collapsed;
                }
            }
            let name = if is_group { format!("▤ {name}") } else { name };
            let label = format!("{}{}{name}{}", if clip { "↳ " } else { "" }, if is_adj { "◐ " } else if is_vec { "◇ " } else if is_text { "T  " } else { "" }, if has_mask && !is_adj { "  ▣" } else { "" }) + if fx { "  fx" } else { "" };
            let label = if is_group { RichText::new(label).strong() } else { RichText::new(label) };
            let grip_w = if touch { 34.0 } else { 18.0 };
            let resp = ui.add(egui::Button::selectable(active, label).right_text("").min_size(vec2((ui.available_width() - grip_w - ui.spacing().item_spacing.x).max(40.0), row_h)));
            if resp.clicked() {
                // Ctrl-click picks several, Shift-click a run of them (on touch: the pick-several switch)
                if mods.command || (pick_many && !mods.shift) {
                    tab.doc.toggle_pick(i);
                } else if mods.shift {
                    tab.doc.pick_range(i);
                } else {
                    tab.doc.pick_only(i);
                }
            }
            if resp.double_clicked() || resp.long_touched() {
                tab.doc.pick_only(i);
                app.dialog = Some(Dialog::RenameLayer(tab.doc.layers[i].name.clone()));
            }
            // drag handle (dots): drag the layer up or down, into or out of a group
            let (gr, grip) = ui.allocate_exact_size(vec2(grip_w, row_h), Sense::drag());
            let col = if grip.hovered() || dragging == Some(i) { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() };
            for dy in [-1.0, 0.0, 1.0] {
                for dx in [-1.0, 1.0] {
                    ui.painter().circle_filled(gr.center() + vec2(dx * 3.5, dy * 6.0), 1.8, col);
                }
            }
            if grip.on_hover_text("Drag to move the layer (onto a group to put it inside)").drag_started() {
                ui.data_mut(|d| d.insert_temp(drag_id, i));
            }
        });
        rows.push((i, row.response.rect, is_group, collapsed));
    }
    if let Some(src) = dragging.filter(|&s| s < tab.doc.layers.len()) {
        use brightwork_core::document::DropPlace;
        let pointer = ui.ctx().pointer_latest_pos();
        // the row under the pointer, and which part of it: top edge, bottom edge, or (a group's) middle
        let target = pointer.and_then(|p| {
            rows.iter().find(|(_, r, _, _)| p.y >= r.top() && p.y < r.bottom()).map(|&(i, r, group, folded)| {
                let f = (p.y - r.top()) / r.height();
                // the lower edge of an open group's row is its inside (that's where its layers show)
                let place = if group && (f >= 0.3 && (f < 0.7 || !folded)) { DropPlace::Into } else if f < 0.5 { DropPlace::Above } else { DropPlace::Below };
                (i, r, place)
            })
        });
        let accent = ui.visuals().selection.stroke.color;
        // dragging one of several picked layers takes them all; dragging another picks just it
        let all = tab.doc.is_picked(src) && tab.doc.picks().len() > 1;
        let moving: Vec<usize> = if all { tab.doc.picks() } else { vec![src] };
        if let Some((t, r, place)) = target.filter(|&(t, _, _)| !moving.iter().any(|&m| tab.doc.block(m).contains(&t))) {
            let p = ui.painter();
            match place {
                DropPlace::Into => {
                    p.rect_stroke(r.shrink(1.0), 4.0, egui::Stroke::new(2.0, accent), egui::StrokeKind::Inside);
                }
                DropPlace::Above => {
                    p.hline(r.x_range(), r.top(), egui::Stroke::new(3.0, accent));
                }
                DropPlace::Below => {
                    p.hline(r.x_range(), r.bottom(), egui::Stroke::new(3.0, accent));
                }
            }
            if ui.input(|i| i.pointer.any_released()) {
                action = Some(Box::new(move |tb: &mut Tab| {
                    let before = tb.doc.clone();
                    let moved = if all {
                        tb.doc.move_picked_to(t, place)
                    } else {
                        tb.doc.pick_only(src);
                        tb.doc.move_to(src, t, place)
                    };
                    if moved {
                        tb.commit(if all { "Move layers" } else { "Move layer" }, before);
                    }
                }));
            }
        }
        ui.ctx().request_repaint();
        if !ui.input(|i| i.pointer.any_down()) {
            ui.data_mut(|d| d.remove::<usize>(drag_id));
        }
    }
    if let Some(a) = action {
        a(tab);
    }

    // properties of the active layer: changes apply live, and become one undo step when the drag ends
    let Some(tab) = app.tabs.get_mut(app.current) else { return };
    ui.add_space(4.0);
    let mut opacity = tab.doc.active_layer().opacity * 100.0;
    let mut blend = tab.doc.active_layer().blend;
    ui.horizontal(|ui| {
        ui.label("Opacity");
        let r = ui.add(egui::Slider::new(&mut opacity, 0.0..=100.0).suffix("%").integer());
        if r.drag_started() || (r.changed() && tab.pending.is_none()) {
            tab.pending.get_or_insert_with(|| ("Layer opacity".into(), tab.doc.clone()));
        }
        if r.changed() {
            tab.doc.active_layer_mut().opacity = opacity / 100.0;
            tab.display.invalidate_all();
        }
        if !r.dragged() && !r.has_focus() {
            if let Some((label, before)) = tab.pending.take() {
                tab.commit(&label, before);
            }
        }
    });
    // groups pass their layers straight through: blend, clip and styles belong to the layers inside
    let is_group = tab.doc.active_layer().is_group;
    if !is_group {
        ui.horizontal(|ui| {
            ui.label("Blend");
            egui::ComboBox::from_id_salt("blend").selected_text(blend.name()).show_ui(ui, |ui| {
                for m in BlendMode::ALL {
                    ui.selectable_value(&mut blend, m, m.name());
                }
            });
        });
    }
    if blend != tab.doc.active_layer().blend {
        let before = tab.doc.clone();
        tab.doc.active_layer_mut().blend = blend;
        tab.commit("Blend mode", before);
    }
    let is_adj = tab.doc.active_layer().is_adjustment();
    if tab.doc.active_layer().mask.is_some() {
        ui.horizontal_wrapped(|ui| {
            let mut on = tab.doc.active_layer().mask_enabled;
            if ui.checkbox(&mut on, "Use mask").changed() {
                let before = tab.doc.clone();
                tab.doc.active_layer_mut().mask_enabled = on;
                tab.commit("Layer mask", before);
            }
            if !is_adj {
                ui.checkbox(&mut tab.edit_mask, "Paint on mask").on_hover_text("Brush and eraser change the mask: black hides, white shows");
            }
        });
    }
    let mut clip = tab.doc.active_layer().clip;
    let edit_adj = if is_group {
        (false, false)
    } else {
        ui.horizontal_wrapped(|ui| {
            if ui.checkbox(&mut clip, "Clip to layer below").on_hover_text("Only show where the layer below has pixels").changed() {
                let before = tab.doc.clone();
                tab.doc.active_layer_mut().clip = clip;
                tab.commit("Clipping mask", before);
            }
            let style = !is_adj && ui.button("fx Style…").on_hover_text("Drop shadow, glow, outline, colour overlay").clicked();
            (is_adj && ui.button("Edit adjustment…").clicked(), style)
        })
        .inner
    };
    let (edit_adj, open_style) = edit_adj;
    let mut new_adj = None;
    ui.horizontal_wrapped(|ui| {
        let buttons: [(&str, &str, fn(&mut Document) -> bool); 7] = [
            ("▤", "Put in a new group (Ctrl+G)", |d| {
                d.group_picked();
                true
            }),
            ("＋", "New layer", |d| {
                d.new_empty_layer();
                true
            }),
            ("⧉", "Duplicate layer", |d| {
                d.duplicate_layer();
                true
            }),
            ("⬆", "Move layer up", |d| d.move_layer(true)),
            ("⬇", "Move layer down", |d| d.move_layer(false)),
            ("⤓", "Merge down (a group: merge it into one layer)", |d| d.merge_down()),
            ("🗑", "Delete layer", |d| d.delete_picked()),
        ];
        ui.menu_button("◐", |ui| {
            ui.label(RichText::new("New adjustment layer").strong());
            if let Some(a) = crate::dialogs::adjustment_layer_menu(ui) {
                new_adj = Some(a);
            }
        })
        .response
        .on_hover_text("New adjustment layer");
        for (icon, label, f) in buttons {
            if ui.add(egui::Button::new(icon).min_size(vec2(row_h, row_h))).on_hover_text(label).clicked() {
                app.edit(label, |d| Ok(f(d)));
            }
        }
        let on = app.pick_many;
        if ui.add(egui::Button::new("✔").selected(on).min_size(vec2(row_h, row_h))).on_hover_text("Pick several layers: tap rows to add or remove them (with a keyboard: Ctrl-click, Shift-click)").clicked() {
            app.pick_many = !on;
        }
    });
    let several = app.tab().map_or(1, |t| t.doc.picks().len());
    if several > 1 {
        ui.label(RichText::new(format!("{several} layers picked: move, line up, space out, group or delete them together")).weak());
    }
    if let Some(a) = new_adj {
        app.add_adjustment_layer(a);
    }
    if edit_adj {
        app.edit_adjustment_layer();
    }
    if open_style {
        app.open_layer_style();
    }
}

fn history(app: &mut App, ui: &mut egui::Ui) {
    let Some(tab) = app.tabs.get_mut(app.current) else { return };
    let (done, undone) = {
        let (d, u) = tab.history.labels();
        (d.iter().map(|s| s.to_string()).collect::<Vec<_>>(), u.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    };
    let mut go: Option<usize> = None;
    egui::ScrollArea::vertical().id_salt("hist").max_height(220.0).stick_to_bottom(true).show(ui, |ui| {
        if ui.selectable_label(done.is_empty(), if tab.history.trimmed { "(older steps)" } else { "Opened" }).clicked() {
            go = Some(0);
        }
        for (i, l) in done.iter().enumerate() {
            if ui.selectable_label(i + 1 == done.len(), l).clicked() {
                go = Some(i + 1);
            }
        }
        for (i, l) in undone.iter().enumerate() {
            if ui.add(egui::Button::selectable(false, RichText::new(l).weak())).clicked() {
                go = Some(done.len() + i + 1);
            }
        }
    });
    if let Some(n) = go {
        if matches!(tab.interaction, Interaction::None) {
            tab.history.go_to(&mut tab.doc, n);
            tab.refresh();
        }
    }
    let mb = tab.history.bytes() as f64 / 1_048_576.0;
    ui.label(RichText::new(format!("Undo memory: {mb:.0} MB")).small().weak());
}

fn histogram(app: &mut App, ui: &mut egui::Ui) {
    let Some(tab) = app.tabs.get_mut(app.current) else { return };
    let key = (tab.history.version(), tab.preview.as_ref().map(|p| p.0), tab.doc.width, tab.doc.height);
    let id = egui::Id::unique(("histogram", tab.slot));
    let cached: Option<((u64, Option<u64>, u32, u32), Arc<[[u32; 256]; 4]>)> = ui.data(|d| d.get_temp(id));
    let hist = match cached {
        Some((k, h)) if k == key => h,
        _ => {
            let h = Arc::new(brightwork_core::adjust::histogram(tab.display.composite()));
            ui.data_mut(|d| d.insert_temp(id, (key, h.clone())));
            h
        }
    };
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 110.0), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4.0, Color32::from_gray(25));
    let colors = [Color32::from_rgba_unmultiplied(255, 70, 70, 110), Color32::from_rgba_unmultiplied(70, 255, 70, 110), Color32::from_rgba_unmultiplied(80, 120, 255, 110), Color32::from_gray(200)];
    let peak = hist[..3].iter().flat_map(|c| c[1..255].iter()).copied().max().unwrap_or(1).max(1) as f32;
    for (ci, chan) in hist.iter().enumerate() {
        let pts: Vec<egui::Pos2> = (0..256)
            .map(|i| egui::pos2(rect.left() + rect.width() * i as f32 / 255.0, rect.bottom() - rect.height() * (chan[i] as f32 / peak).min(1.0)))
            .collect();
        p.add(egui::Shape::line(pts, egui::Stroke::new(if ci == 3 { 1.5 } else { 1.0 }, colors[ci])));
    }
}

pub fn status_bar(app: &mut App, ui: &mut egui::Ui) {
    egui::Panel::bottom("status").show(ui, |ui| {
        ui.horizontal(|ui| {
            if let Some(label) = app.busy() {
                ui.spinner();
                ui.label(label.to_string());
                ui.separator();
            }
            if let Some(t) = app.tab() {
                ui.label(format!("{} × {} px", t.doc.width, t.doc.height));
                ui.separator();
                ui.label(format!("{} layer{}", t.doc.layers.len(), if t.doc.layers.len() == 1 { "" } else { "s" }));
                if let Some(b) = t.doc.selection.as_ref().and_then(|s| selection::bounds(s)) {
                    ui.separator();
                    ui.label(format!("Selection {} × {}", b.w, b.h));
                }
                if let Some(pos) = ui.ctx().pointer_hover_pos() {
                    if t.view.viewport.contains(pos) {
                        let c = t.view.to_canvas(pos);
                        if c.x >= 0.0 && c.y >= 0.0 && c.x < t.doc.width as f32 && c.y < t.doc.height as f32 {
                            let px = t.display.composite().get_pixel(c.x as u32, c.y as u32).0;
                            ui.separator();
                            ui.label(format!("x {} y {}   R {} G {} B {} A {}", c.x as u32, c.y as u32, px[0], px[1], px[2], px[3]));
                        }
                    }
                }
            }
        });
    });
}

pub fn tab_strip(app: &mut App, ui: &mut egui::Ui) {
    let mut close = None;
    let touch = app.touch_mode;
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        for (i, t) in app.tabs.iter().enumerate() {
            let label = format!("{}{}", if t.dirty() { "• " } else { "" }, t.title);
            if ui.selectable_label(i == app.current, label).clicked() {
                app.current = i;
            }
            let size = if touch { 40.0 } else { 20.0 };
            let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::click());
            let c = if resp.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() };
            if resp.hovered() {
                ui.painter().rect_filled(rect, 4.0, ui.visuals().widgets.hovered.bg_fill);
            }
            let r = size * 0.2;
            let st = egui::Stroke::new(1.6, c);
            ui.painter().line_segment([rect.center() + vec2(-r, -r), rect.center() + vec2(r, r)], st);
            ui.painter().line_segment([rect.center() + vec2(-r, r), rect.center() + vec2(r, -r)], st);
            if resp.on_hover_text("Close").clicked() {
                close = Some(t.slot);
            }
            ui.add_space(6.0);
        }
    });
    if let Some(s) = close {
        app.close_tab(s);
    }
}

pub fn welcome(app: &mut App, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.2);
        ui.heading(RichText::new("Brightwork").size(36.0));
        ui.label("Open a photo, drop one here, or start a blank picture.");
        ui.add_space(16.0);
        let big = vec2(220.0, if app.touch_mode { 56.0 } else { 36.0 });
        if ui.add(egui::Button::new("Open a picture…").min_size(big)).clicked() {
            app.open_dialog(&ctx);
        }
        if ui.add(egui::Button::new("New blank picture…").min_size(big)).clicked() {
            app.dialog = Some(Dialog::new_image(None));
        }
        if ui.add(egui::Button::new("Paste from clipboard").min_size(big)).clicked() {
            app.paste(true);
        }
        if !app.recent.is_empty() {
            ui.add_space(20.0);
            ui.label(RichText::new("Recent").strong());
            for p in app.recent.clone().into_iter().take(8) {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string();
                if ui.link(name).on_hover_text(p.display().to_string()).clicked() {
                    app.open_path(&ctx, p);
                }
            }
        }
    });
}

pub fn toast(app: &mut App, ctx: &egui::Context) {
    if let Some(n) = app.tabs.iter_mut().find_map(|t| t.note.take()) {
        app.say(n);
    }
    let Some((text, at, is_error)) = app.toast.clone() else { return };
    // long messages stay up longer
    let life = if is_error { 7.0 } else { 2.5 } + text.chars().count() as f32 / 40.0;
    if at.elapsed().as_secs_f32() > life {
        app.toast = None;
        return;
    }
    egui::Area::new(egui::Id::unique("toast")).anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -48.0)).interactable(true).show(ctx, |ui| {
        egui::Frame::popup(ui.style()).fill(if is_error { Color32::from_rgb(120, 30, 30) } else { Color32::from_gray(45) }).show(ui, |ui| {
            ui.set_max_width(520.0);
            if ui.add(egui::Label::new(RichText::new(text).color(Color32::WHITE)).sense(Sense::click())).clicked() {
                app.toast = None;
            }
        });
    });
    ctx.request_repaint_after(std::time::Duration::from_millis(250));
}
