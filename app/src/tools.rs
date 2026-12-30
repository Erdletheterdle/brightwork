//! The tools and their settings.

use brightwork_core::paint::{Brush, GradientShape};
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
    Fill,
    Gradient,
    Eyedropper,
    Text,
}

impl Tool {
    pub const ALL: [Tool; 14] = [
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
        Tool::Fill,
        Tool::Gradient,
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
            Tool::Fill => "Fill",
            Tool::Gradient => "Gradient",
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
            Tool::Fill => Key::G,
            Tool::Gradient => Key::D,
            Tool::Eyedropper => Key::I,
            Tool::Text => Key::T,
        })
    }

    /// Tools that change pixels of the active layer.
    pub fn paints(self) -> bool {
        matches!(self, Tool::Brush | Tool::Eraser | Tool::Clone | Tool::Fill | Tool::Gradient | Tool::Move)
    }
}

pub struct Settings {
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
