# Brightwork

A layered photo editor for Windows, written in Rust. Built for both mouse and touch screens.

## What it does

- **Layers**: opacity, 18 blend modes, masks, lock and hide, merge and flatten.
- **Tools**: brush, eraser, clone stamp, fill, gradient, eyedropper and text. Rectangle, ellipse, lasso and magic-wand selections, with feathering. Also crop and move.
- **Adjustments, with live preview**: levels, curves, exposure, hue and saturation, vibrance, white balance, colour balance, shadows and highlights, black and white, channel mixer and more.
- **Filters**: blurs (Gaussian, box, motion, zoom), unsharp mask, clarity, dehaze, noise, emboss, pixelate, vignette and glow.
- **Image**: resize (Lanczos), canvas size, rotate by any angle, flip.
- **Files**: opens and exports PNG, JPEG, WebP, TIFF, BMP, GIF, ICO, TGA and QOI. `.bwork` project files keep layers and masks.
- **Safety**: unlimited undo with a history panel. Unsaved work is autosaved and offered back after a crash. Saves are atomic.

## Touch

- Touch mode switches on at the first finger touch and gives bigger controls. You can also pick it under View.
- Pinch to zoom; drag with two fingers to pan.
- Tap with two fingers to undo, with three to redo.
- Pen pressure controls brush size and opacity. Fingers can be set to pan only, so you draw with the pen.
- Long-press works as a right-click.

## Build

```
cargo build --release -p brightwork                                      # this machine
cargo build --release --target x86_64-pc-windows-gnu -p brightwork       # Windows exe from macOS/Linux (needs mingw-w64)
cargo test -p brightwork-core
```

Use `brightwork --selftest report.txt` to run the engine checks without opening a window.
