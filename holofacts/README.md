# Holos Stark Lab — Holofacts for XREAL 1S

Dual-mode HTML visualizations that render as interactive Mono previews inline in T3 Code (`html_render`) and launch into **true Full-SBS `3840×1080 @ 60 Hz` (`1920×1080` per eye)** floating AR holograms on the XREAL 1S with live 60 Hz Holos head tracking and optional bare-hand controls.

## Quick Start

```bash
# Install `holofact-view`, runtime, templates, and the `holofact` agent skill
./scripts/install.sh

# Check the glasses and try spatial hand controls
holos glasses status
holofact-view --hands holofacts/templates/volumetric-transformer.html --clear

# Launch showcase volumetric 3D holograms & arcade game (pure #000000 floats in Clear AR tint; Esc restores 2D)
holofact-view holofacts/templates/game-hyper-prism.html --clear
holofact-view holofacts/templates/volumetric-quantum-circuit.html --clear
holofact-view holofacts/templates/volumetric-spacetime-kerr.html --clear
holofact-view holofacts/templates/volumetric-transformer.html --clear
holofact-view holofacts/templates/volumetric-surface.html --clear

# Launch interactive 2.5D depth-plane dioramas (1080p per-eye typography)
holofact-view holofacts/templates/layers-gpu-frame-pipeline.html --clear
holofact-view holofacts/templates/layers-architecture.html --clear

# Headless optical & console audit (zero display mode switch)
holofact-view --audit holofacts/templates/volumetric-transformer.html --all-steps

# Pack a self-contained single-file HTML for T3 Code html_render
holofact-view --pack holofacts/templates/volumetric-transformer.html --out /tmp/transformer-packed.html
```

## Spatial hand controls

Run `holofact-view --hands <file.html>` to temporarily enable spatial tracking through Holos. Without the flag, the viewer leaves a disabled webcam off. When tracking is already enabled in desktop mode, the viewer switches it to spatial mode for the session. Closing the viewer restores the settings it changed. For a hands-only preview, combine `--hands --mode mono --no-head-track`.

| Gesture | Volumetric scene | Layered diagram |
| --- | --- | --- |
| Pinch and drag | Orbit around the focus point | Peek between depth planes, then release to return |
| Spread or bring two hands together | Zoom in or out | — |
| Swipe left / right | Previous / next step | Previous / next step |

A small cyan 21-joint wireframe appears at the lower right of each eye only while a hand is visible. Both eyes see the same outline at zero parallax. Games using `gameMode: true` can handle raw frames with `holo.onHands(fn)` and supply their own gestures.

The viewer prefers `holos`, `holos-display` and `holos.sock`. It falls back independently to `xreal-sense`, `xreal` and `xreal-sense.sock` for older installations. Hand controls require a Holos daemon that reports hands. Standalone packed previews and optical audits run without a tracking bridge.

## Layout
- `bin/holofact-view` — Zero-dependency `/usr/bin/node` CLI (HTTP server, ephemeral RFC 6455 WebSocket pose and hands bridge, crash-safe DP-1 3D lifecycle, Gate 3 detection hooks, `--audit`, `--pack`, `--recover`).
- `lib/` — Modular `ws-bridge.mjs`, `lifecycle.mjs`, `packer.mjs`, and `auditor.mjs`.
- `runtime/` — `holofact-core.js`, `holofact-stereo.js` (Type A volumetric Three.js), `holofact-layers.js` (Type B 2.5D DOM/SVG), `holofact-loader.js`.
- `templates/` — 7 reference Holofacts (volumetric 3D, 2.5D layered diagrams, and stereoscopic 3D arcade game).
- `tests/` — Run `node --test holofacts/tests/*.test.mjs` for optics, gestures, IPC, packing and viewer lifecycle tests.
- `../skills/holofact/` — Agent skill (`SKILL.md` + `REFERENCE.md`) installed across all local coding agent harnesses.

## Controls
| Key | Action |
| --- | --- |
| `Space` | Play / pause animation |
| `←` / `→` or `1`–`9` | Previous / next / direct narrated step |
| `[` / `]` | Decrease / increase stereo depth (`0%`–`150%`) |
| `R` | Recenter camera & Holos head pose |
| `M` | Cycle `Full-SBS` / `Mono` / `Anaglyph` / `Top-Bottom` |
| `H` | Toggle live Holos head-coupled parallax |
| `Esc` | Close viewer and immediately restore 2D `1920×1200@120Hz` |
