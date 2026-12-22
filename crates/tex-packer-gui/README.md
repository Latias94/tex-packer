# tex-packer-gui

[![crates.io](https://img.shields.io/crates/v/tex-packer-gui.svg)](https://crates.io/crates/tex-packer-gui)

Desktop Atlas Inspector & Project Editor for `tex-packer`, built with `egui` / `eframe 0.38` (`wgpu`) over [`tex-packer-pipeline`](https://crates.io/crates/tex-packer-pipeline) (MSRV Rust `1.98`).

## Launch

```bash
cargo install tex-packer-gui
tex-packer-gui ./sprites

# Or run directly from the workspace against a sprite folder or atlas.toml:
cargo run -p tex-packer-gui --release -- ./sprites
cargo run -p tex-packer-gui --release -- ./atlas.toml
```

## Capabilities

- **Quick Setup & Live Advisor**: 6 engine-contract presets plus an instant **Asset Advisor** card computed from cached decoded pixels (zero extra disk decoding), with progressive-disclosure Advanced GPU/Packing/Output panels.
- **Full `v0.6` Controls**: Co-page Group mode, Bleed Threshold (with Auto reset), Tangent Normal rotation convention, KTX2 `Texture2DArray`, pure-Rust BC4/BC5/BC6H/BC7 GPU compression & effort, and `TPAT` Binary / Rust codegen metadata outputs.
- **100% CLI Parity**: Opens and saves `atlas.toml` projects as well as ad-hoc asset folders; real exports always re-discover fresh files, sidecars, and Aseprite tags from disk and never get preempted by auto-previews.
- **Responsive Architecture**: `Arc`-shared decoded assets and `Arc<Atlas>` rendering, 100 ms debounced monotonic cancellable jobs on a single panic-isolated background worker thread, and immediate `request_repaint()` wakeup.
- **Diagnostic Viewport & Overlays**: O(1) GPU tiled checkerboard with pan/zoom, premultiplied-alpha accuracy, multi-page / multi-channel PBR / mip-level switching, virtualized sprite search, Animations clip inspector, and non-destructive Content / Allocation / Co-page Group / Pivot / Nine-Slice / Tight Polygon / Dedup Alias overlays.
