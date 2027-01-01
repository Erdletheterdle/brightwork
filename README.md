# Brightwork

A layered photo editor for Windows, written in Rust. Built for both mouse and touch screens.

## What it does

- **Layers**: opacity, 18 blend modes, masks you can paint on, clipping masks, lock and hide, merge and flatten.
- **Adjustment layers**: non-destructive levels, curves, hue and saturation, gradient map, photo filter and more, each limited by its own mask.
- **Layer styles**: drop shadow, outer and inner glow, inner shadow, outline and colour overlay, all live.
- **Free transform** (Ctrl+T): move, scale and rotate a layer or a selection with handles, or with two fingers.
- **Tools**: brush, eraser, clone stamp, spot healing, retouch (dodge, burn, sponge, smudge, blur, sharpen), fill, gradient, shapes, eyedropper and text. Rectangle, ellipse, lasso, magic-wand and colour-range selections, with feathering. Also crop and move.
- **Vectors and text**: the Pen tool draws and reshapes curves; shapes stay sharp and editable and export to SVG. Combine shapes: unite, subtract, keep the overlap or cut it out. Text stays editable (tap it again with the Text tool) and can be turned into shapes.
- **Lining things up**: rulers (Ctrl+R) with guides you drag out of them, a grid, and snapping for selections, shapes, crops and moved layers. Align a layer to the canvas or selection, and space out the layers of a group evenly. Drag layers by their handle to reorder them.
- **Layer groups**: fold layers into groups; a group's visibility and opacity apply to everything inside, and it moves, duplicates and merges as one.
- **Content-aware fill**: select something and remove it; the gap is rebuilt from its surroundings.
- **Adjustments, with live preview**: levels, curves, exposure, hue and saturation, vibrance, white balance, colour balance, shadows and highlights, black and white, channel mixer and more.
- **Filters**: blurs (Gaussian, box, motion, zoom), unsharp mask, clarity, dehaze, noise, emboss, pixelate, vignette and glow.
- **Image**: resize (Lanczos), canvas size, rotate by any angle, flip.
- **Files**: opens and exports PNG, JPEG, WebP, TIFF, BMP, GIF, ICO, TGA and QOI. `.bwork` project files keep layers and masks.
- **Picking several layers**: Ctrl-click or Shift-click layers (on touch, the ✔ switch) to move, line up, space out, group, drag or delete them together.
- **Windows**: `.bwork` projects open by double-click, pictures list Brightwork under "Open with" (your default app stays the default), and opening a file while Brightwork is running adds it as a tab. `Brightwork.exe --unregister` takes the file-type entries out again.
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

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
