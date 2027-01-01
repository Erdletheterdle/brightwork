#!/bin/sh
# Drives the real interface with clicks, drags and keys, and saves a screenshot of each scenario.
# Usage: tools/ui-checks.sh photo.jpg [out-dir]     (macOS/Linux build; window is 1280×800 points)
# Look at the pictures afterwards: each name says what should be on screen.
set -eu
photo="$1"
out="${2:-ui-checks}"
bin="${BIN:-target/release/brightwork}"
mkdir -p "$out"
home="$(mktemp -d)"
run() {
    rm -rf "$home"/*
    HOME="$home" BRIGHTWORK_SHOT="$out/$1.png" BRIGHTWORK_SCRIPT="size=1280x800;$2" timeout 90 "$bin" "$photo" >/dev/null 2>&1 || true
    echo "$out/$1.png"
}
T=click=60,394          # Text tool
MOVE=click=60,91        # Move tool
LAYER=click=192,13      # Layer menu
run text-typed-live          "$T;click=300,420;type=Hello world"
run text-edit-reopens        "$T;click=300,420;type=Hello world;click=741,407;wait=10;click=320,440;wait=5;type= again"
run text-cancel-restores     "$T;click=300,420;type=Hello world;click=741,407;wait=10;click=320,440;wait=5;type= again;click=859,407"
run group-ctrl-g-and-move    "vcircle;vstar;key=ctrl+g;$MOVE;drag=600,420,800,420"
run group-folded-layer-menu  "vcircle;vstar;key=ctrl+g;click=1100,104;$LAYER"
run shapes-overlap-via-menu  "vcircle;vstar;$LAYER;click=230,312;wait=10;move=400,312;move=440,340;click=486,386"
run drag-layer-into-group    "vcircle;vstar;layer;key=ctrl+g;drag=1260,197,1200,104"
run drag-layer-out-to-bottom "vcircle;vstar;layer;key=ctrl+g;drag=1260,197,1200,104;drag=1260,135,1200,236"
run align-star-top-right     "vstar;$MOVE;click=958,45;click=992,45"
run picked-two-top-edges     "vcircle;vstar;ctrlclick=1100,135;$MOVE;click=992,45"
run picked-two-ctrl-g        "vcircle;vstar;ctrlclick=1100,135;key=ctrl+g"
run picked-two-moved-down    "vcircle;vstar;ctrlclick=1100,135;$MOVE;drag=600,300,600,450"
run picked-shift-run-tops    "vcircle;vstar;shiftclick=1100,166;$MOVE;click=992,45"
run picked-two-dragged-down  "vcircle;vstar;ctrlclick=1100,135;drag=1260,104,1260,178"
run phone-pick-two-switch    "size=412x900;touch;vcircle;vstar;sheet;wait=5;scroll=200,600,300;wait=5;click=166,607;wait=5;scroll=200,600,-300;wait=5;click=230,515;wait=5;scroll=200,600,300;wait=5"
run rulers-guides-snap       "vstar;key=ctrl+r;drag=500,96,500,300;drag=100,300,420,300;$MOVE;drag=560,420,528,423"
run brush-on-shape-warns     "vcircle;vstar;click=600,400"
run brush-on-shape-undo      "vcircle;vstar;click=600,400;key=ctrl+z"
rm -rf "$home"
