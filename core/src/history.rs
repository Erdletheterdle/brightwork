//! Undo and redo with a memory budget.
//!
//! Two kinds of steps:
//! * `State`: whole-document snapshots. Cheap, because layer buffers are shared `Arc`s: only the layers
//!   an edit replaced are held twice. Used for filters, adjustments, layer changes and canvas changes.
//! * `Pixels`: just the rectangle a brush stroke or fill touched, before and after.

use crate::document::{paste_image, Document, Rect};
use image::RgbaImage;
use std::collections::HashSet;
use std::sync::Arc;

enum Change {
    State { before: Document, after: Document },
    Pixels { layer_id: u64, rect: Rect, before: RgbaImage, after: RgbaImage },
}

struct Entry {
    id: u64,
    label: String,
    bytes: usize,
    change: Change,
}

pub struct History {
    undo: Vec<Entry>,
    redo: Vec<Entry>,
    budget: usize,
    next_id: u64,
    saved_at: u64,
    /// Set when the oldest steps were dropped to stay in budget.
    pub trimmed: bool,
}

/// Oldest steps are forgotten once the history holds more than this (and more than `MIN_STEPS` steps).
pub const DEFAULT_BUDGET: usize = 2 << 30;
const MIN_STEPS: usize = 3;

impl Default for History {
    fn default() -> Self {
        History::new(DEFAULT_BUDGET)
    }
}

fn unique_bytes(a: &Document, b: &Document) -> usize {
    let shared: HashSet<*const RgbaImage> = b.layers.iter().map(|l| Arc::as_ptr(&l.pixels)).collect();
    let shared_masks: HashSet<*const image::GrayImage> = b.layers.iter().filter_map(|l| l.mask.as_ref().map(Arc::as_ptr)).collect();
    let mut n = 0;
    for l in &a.layers {
        if !shared.contains(&Arc::as_ptr(&l.pixels)) {
            n += l.pixels.as_raw().len();
        }
        if let Some(m) = &l.mask {
            if !shared_masks.contains(&Arc::as_ptr(m)) {
                n += m.as_raw().len();
            }
        }
    }
    if let Some(s) = &a.selection {
        if b.selection.as_ref().is_none_or(|t| !Arc::ptr_eq(s, t)) {
            n += s.as_raw().len();
        }
    }
    n + 256
}

impl History {
    pub fn new(budget: usize) -> Self {
        History { undo: vec![], redo: vec![], budget, next_id: 1, saved_at: 0, trimmed: false }
    }

    fn push(&mut self, label: String, bytes: usize, change: Change) {
        let id = self.next_id;
        self.next_id += 1;
        self.undo.push(Entry { id, label, bytes, change });
        self.redo.clear();
        let mut total: usize = self.undo.iter().map(|e| e.bytes).sum();
        while total > self.budget && self.undo.len() > MIN_STEPS {
            total -= self.undo.remove(0).bytes;
            self.trimmed = true;
        }
    }

    /// Record a change made to `after`; `before` is a clone taken before the change.
    pub fn record_state(&mut self, label: impl Into<String>, before: Document, after: &Document) {
        let bytes = unique_bytes(&before, after) + unique_bytes(after, &before);
        self.push(label.into(), bytes, Change::State { before, after: after.clone() });
    }

    /// Record a change to one rectangle of one layer.
    pub fn record_pixels(&mut self, label: impl Into<String>, layer_id: u64, rect: Rect, before: RgbaImage, after: RgbaImage) {
        if rect.is_empty() {
            return;
        }
        let bytes = before.as_raw().len() + after.as_raw().len();
        self.push(label.into(), bytes, Change::Pixels { layer_id, rect, before, after });
    }

    fn apply(change: &Change, doc: &mut Document, forward: bool) {
        match change {
            Change::State { before, after } => *doc = if forward { after.clone() } else { before.clone() },
            Change::Pixels { layer_id, rect, before, after } => {
                if let Some(layer) = doc.layers.iter_mut().find(|l| l.id == *layer_id) {
                    paste_image(layer.pixels_mut(), if forward { after } else { before }, rect.x, rect.y);
                }
            }
        }
    }

    /// Undo the last step. Returns its label.
    pub fn undo(&mut self, doc: &mut Document) -> Option<String> {
        let e = self.undo.pop()?;
        Self::apply(&e.change, doc, false);
        let label = e.label.clone();
        self.redo.push(e);
        Some(label)
    }

    pub fn redo(&mut self, doc: &mut Document) -> Option<String> {
        let e = self.redo.pop()?;
        Self::apply(&e.change, doc, true);
        let label = e.label.clone();
        self.undo.push(e);
        Some(label)
    }

    /// Undo or redo until `steps` steps are applied (for clicking in the history list).
    pub fn go_to(&mut self, doc: &mut Document, steps: usize) {
        while self.undo.len() > steps && self.undo(doc).is_some() {}
        while self.undo.len() < steps && self.redo(doc).is_some() {}
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn undo_label(&self) -> Option<&str> {
        self.undo.last().map(|e| e.label.as_str())
    }
    pub fn redo_label(&self) -> Option<&str> {
        self.redo.last().map(|e| e.label.as_str())
    }
    /// Labels of applied steps (oldest first) and of undone ones (next redo first).
    pub fn labels(&self) -> (Vec<&str>, Vec<&str>) {
        (self.undo.iter().map(|e| e.label.as_str()).collect(), self.redo.iter().rev().map(|e| e.label.as_str()).collect())
    }
    pub fn bytes(&self) -> usize {
        self.undo.iter().chain(&self.redo).map(|e| e.bytes).sum()
    }

    fn current(&self) -> u64 {
        self.undo.last().map_or(0, |e| e.id)
    }
    pub fn mark_saved(&mut self) {
        self.saved_at = self.current();
    }
    /// Identifies the current state; pass it back to `mark_saved_version` once a background save of it finishes.
    pub fn version(&self) -> u64 {
        self.current()
    }
    pub fn mark_saved_version(&mut self, v: u64) {
        self.saved_at = v;
    }
    /// Steps applied right now (for the history list).
    pub fn position(&self) -> usize {
        self.undo.len()
    }
    pub fn is_dirty(&self) -> bool {
        self.saved_at != self.current()
    }
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.saved_at = 0;
        self.trimmed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{crop_image, Layer};
    use image::Rgba;

    #[test]
    fn state_and_pixel_steps_undo_and_redo() {
        let mut doc = Document::new(4, 4, [0, 0, 0, 255]).unwrap();
        let mut h = History::default();
        assert!(!h.is_dirty());

        let before = doc.clone();
        doc.add_layer(Layer::filled("L", 4, 4, [255, 0, 0, 255]));
        h.record_state("New layer", before, &doc);

        let id = doc.layers[1].id;
        let r = Rect::new(1, 1, 2, 2);
        let old = crop_image(&doc.layers[1].pixels, r);
        for y in 1..3 {
            for x in 1..3 {
                doc.layers[1].pixels_mut().put_pixel(x, y, Rgba([0, 255, 0, 255]));
            }
        }
        h.record_pixels("Brush", id, r, old, crop_image(&doc.layers[1].pixels, r));
        assert!(h.is_dirty());

        assert_eq!(h.undo(&mut doc).as_deref(), Some("Brush"));
        assert_eq!(doc.layers[1].pixels.get_pixel(1, 1).0, [255, 0, 0, 255]);
        assert_eq!(h.undo(&mut doc).as_deref(), Some("New layer"));
        assert_eq!(doc.layers.len(), 1);
        assert!(!h.is_dirty());
        h.go_to(&mut doc, 2);
        assert_eq!(doc.layers[1].pixels.get_pixel(2, 2).0, [0, 255, 0, 255]);
        h.mark_saved();
        assert!(!h.is_dirty());
        h.undo(&mut doc);
        assert!(h.is_dirty());
    }

    #[test]
    fn new_step_clears_redo() {
        let mut doc = Document::new(2, 2, [0; 4]).unwrap();
        let mut h = History::default();
        let b = doc.clone();
        doc.new_empty_layer();
        h.record_state("a", b, &doc);
        h.undo(&mut doc);
        assert!(h.can_redo());
        let b = doc.clone();
        doc.new_empty_layer();
        h.record_state("b", b, &doc);
        assert!(!h.can_redo());
    }

    #[test]
    fn budget_drops_oldest_but_keeps_a_few() {
        let mut doc = Document::new(100, 100, [0; 4]).unwrap();
        let mut h = History::new(100_000);
        for i in 0..10 {
            let b = doc.clone();
            doc.layers[0].pixels_mut().put_pixel(0, 0, Rgba([i, 0, 0, 255]));
            h.record_state(format!("step {i}"), b, &doc);
        }
        let (done, _) = h.labels();
        assert!(done.len() >= 3 && done.len() < 10, "{}", done.len());
        assert!(h.trimmed);
        assert_eq!(*done.last().unwrap(), "step 9");
    }
}
