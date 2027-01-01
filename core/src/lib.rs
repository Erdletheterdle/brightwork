//! Brightwork's image engine: documents, layers, adjustments, filters, painting, undo and file I/O.
//! No GUI code lives here, so all of it can be tested headless.

pub mod adjust;
pub mod blend;
pub mod color;
pub mod document;
pub mod effects;
pub mod filter;
pub mod history;
pub mod io;
pub mod paint;
pub mod retouch;
pub mod selection;
pub mod shapes;
pub mod text;
pub mod transform;
pub mod vector;

pub use document::{Document, Layer, Rect};
