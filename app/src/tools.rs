//! The tools and their settings.

use brightwork_core::paint::{Brush, GradientShape};
use brightwork_core::retouch::RetouchKind;
use brightwork_core::selection::Combine;
use brightwork_core::text::{Align, TextStyle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Hand,
    Move,
    RectSelect,
    EllipseSelect,
    Lasso,
    MagicWand,
    Crop,
    Brush,
    Eraser,
    Clone,
    Heal,
    Retouch,
    Fill,
    Gradient,
    Shape,
    Pen,
    Eyedropper,
    Text,
}

impl Tool {
    pub const ALL: [Tool; 18] = [
        Tool::Hand,
        Tool::Move,
        Tool::RectSelect,
        Tool::EllipseSelect,
        Tool::Lasso,
        Tool::MagicWand,
        Tool::Crop,
        Tool::Brush,
        Tool::Eraser,
        Tool::Clone,
        Tool::Heal,
        Tool::Retouch,
        Tool::Fill,
        Tool::Gradient,
        Tool::Shape,
        Tool::Pen,
        Tool::Eyedropper,
        Tool::Text,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Tool::Hand => "Hand (pan)",
            Tool::Move => "Move layer",
            Tool::RectSelect => "Rectangle select",
            Tool::EllipseSelect => "Ellipse select",
            Tool::Lasso => "Lasso select",
            Tool::MagicWand => "Magic wand",
            Tool::Crop => "Crop",
            Tool::Brush => "Brush",
            Tool::Eraser => "Eraser",
            Tool::Clone => "Clone stamp",
            Tool::Heal => "Spot healing brush",
            Tool::Retouch => "Retouch brush (dodge, burn, sponge, smudge, blur, sharpen)",
            Tool::Fill => "Fill",
            Tool::Gradient => "Gradient",
            Tool::Shape => "Shapes",
            Tool::Pen => "Pen (editable paths)",
            Tool::Eyedropper => "Eyedropper",
            Tool::Text => "Text",
        }
    }

    pub fn key(self) -> Option<eframe::egui::Key> {
        use eframe::egui::Key;
        Some(match self {
            Tool::Hand => Key::H,
            Tool::Move => Key::V,
            Tool::RectSelect => Key::M,
            Tool::EllipseSelect => Key::E,
            Tool::Lasso => Key::L,
            Tool::MagicWand => Key::W,
            Tool::Crop => Key::C,
            Tool::Brush => Key::B,
            Tool::Eraser => Key::X,
            Tool::Clone => Key::S,
            Tool::Heal => Key::J,
            Tool::Retouch => Key::O,
            Tool::Fill => Key::G,
            Tool::Gradient => Key::D,
            Tool::Shape => Key::U,
            Tool::Pen => Key::P,
            Tool::Eyedropper => Key::I,
            Tool::Text => Key::T,
        })
    }

    /// Tools that change pixels of the active layer.
    pub fn paints(self) -> bool {
        matches!(self, Tool::Brush | Tool::Eraser | Tool::Clone | Tool::Heal | Tool::Retouch | Tool::Fill | Tool::Gradient | Tool::Move)
    }
}

/// The retouch brush's modes, each remembering its own settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetouchMode {
    Dodge,
    Burn,
    Sponge,
    Smudge,
    Blur,
    Sharpen,
}

impl RetouchMode {
    pub const ALL: [RetouchMode; 6] = [RetouchMode::Dodge, RetouchMode::Burn, RetouchMode::Sponge, RetouchMode::Smudge, RetouchMode::Blur, RetouchMode::Sharpen];
    pub fn name(self) -> &'static str {
        match self {
            RetouchMode::Dodge => "Dodge (lighten)",
            RetouchMode::Burn => "Burn (darken)",
            RetouchMode::Sponge => "Sponge (saturation)",
            RetouchMode::Smudge => "Smudge",
            RetouchMode::Blur => "Blur",
            RetouchMode::Sharpen => "Sharpen",
        }
    }
}

pub struct Settings {
    /// Rulers along the top and left of the picture (drag out of them for guides).
    pub show_rulers: bool,
    pub show_grid: bool,
    /// Grid spacing in picture pixels.
    pub grid_size: f32,
    /// Selections, shapes, crops and moved layers snap to guides, the canvas and the grid.
    pub snap: bool,
    pub shape: brightwork_core::shapes::ShapeKind,
    pub shape_fill: bool,
    pub shape_stroke: bool,
    pub shape_stroke_width: f32,
    pub pen_mode: crate::pen::PenMode,
    pub retouch_mode: RetouchMode,
    /// Settings for each retouch mode (index = RetouchMode as usize).
    pub retouch: [RetouchKind; 6],
    pub retouch_size: f32,
    pub retouch_hardness: f32,
    pub heal_size: f32,
    pub brush: Brush,
    pub eraser: Brush,
    pub clone: Brush,
    pub select_mode: Combine,
    pub feather: f32,
    pub wand_tolerance: u8,
    pub wand_contiguous: bool,
    pub fill_tolerance: u8,
    pub fill_contiguous: bool,
    pub fill_all_layers: bool,
    pub gradient: GradientShape,
    pub gradient_to_transparent: bool,
    pub pick_radius: u32,
    pub pick_all_layers: bool,
    pub text: TextStyle,
    pub font: Option<(String, std::path::PathBuf)>,
    pub crop_ratio: Option<(f32, f32)>,
    /// Finger touches pan and zoom instead of drawing (set automatically once a pen is used).
    pub fingers_pan: bool,
    /// Clone stamp: the point to copy from, whether the next tap sets it, and the offset once painting starts.
    pub clone_source: Option<(f32, f32)>,
    pub clone_pick_source: bool,
    pub clone_offset: Option<(i32, i32)>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            show_rulers: false,
            show_grid: false,
            grid_size: 100.0,
            snap: true,
            shape: brightwork_core::shapes::ShapeKind::Rectangle,
            shape_fill: true,
            shape_stroke: false,
            shape_stroke_width: 6.0,
            pen_mode: crate::pen::PenMode::Draw,
            retouch_mode: RetouchMode::Dodge,
            retouch: [RetouchKind::dodge(), RetouchKind::burn(), RetouchKind::sponge(), RetouchKind::smudge(), RetouchKind::blur(), RetouchKind::sharpen()],
            retouch_size: 60.0,
            retouch_hardness: 0.3,
            heal_size: 30.0,
            brush: Brush::default(),
            eraser: Brush { hardness: 0.8, ..Brush::default() },
            clone: Brush { size: 40.0, hardness: 0.5, ..Brush::default() },
            select_mode: Combine::Replace,
            feather: 0.0,
            wand_tolerance: 32,
            wand_contiguous: true,
            fill_tolerance: 32,
            fill_contiguous: true,
            fill_all_layers: false,
            gradient: GradientShape::Linear,
            gradient_to_transparent: false,
            pick_radius: 0,
            pick_all_layers: true,
            text: TextStyle { align: Align::Left, ..TextStyle::default() },
            font: None,
            crop_ratio: None,
            fingers_pan: false,
            clone_source: None,
            clone_pick_source: false,
            clone_offset: None,
        }
    }
}
