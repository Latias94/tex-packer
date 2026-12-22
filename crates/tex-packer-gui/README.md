# tex-packer-gui

Desktop Atlas Inspector & Project Editor for `tex-packer`, built with `egui` / `eframe 0.38` (`wgpu`) over `tex-packer-pipeline` (MSRV Rust 1.98).

## Launch

```bash
cargo run -p tex-packer-gui --release -- ./sprites
# or open an existing atlas.toml project directly:
cargo run -p tex-packer-gui --release -- ./atlas.toml
```

## Capabilities

- Progressive-disclosure **Quick Setup** (6 engine-contract presets + live **Asset Advisor** recommendation card computed in `< 5 ms` from cached decoded pixels) with collapsed Advanced GPU/Packing/Output panels
- Full v0.6 controls: Co-page Group mode, Bleed Threshold (with Auto reset), Tangent Normal rotation convention, KTX2 `Texture2DArray`, pure-Rust BC4/BC5/BC6H/BC7 GPU compression & effort, and `TPAT` Binary / Rust codegen metadata outputs
- Opens and saves `atlas.toml` manifests as well as ad-hoc asset folders with 100% CLI parity; real exports always re-discover fresh files, sidecars, and Aseprite tags from disk
- Caches decoded sprites via `Arc` and shares immutable `Arc<Atlas>` across frames (zero per-frame pixel or atlas clones)
- Debounced, monotonic revision-gated, cancellable background builds with immediate `request_repaint()` wakeup
- O(1) GPU tiled checkerboard viewport with pan/zoom, premultiplied-alpha accuracy, and multi-page, multi-channel PBR, and mip-level switching
- Non-destructive diagnostic overlays: Content bounds, Allocation/Gutter bounds, Co-page Group color outlines, Pivot crosshairs, Nine-Slice guides (respecting selected dedup alias), Tight Convex Polygons, and clickable Deduplicated Physical Region aliases
- Virtualized searchable sprite list and Animations clip inspector
