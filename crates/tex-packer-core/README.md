# tex-packer-core

[![crates.io](https://img.shields.io/crates/v/tex-packer-core.svg)](https://crates.io/crates/tex-packer-core)
[![docs.rs](https://docs.rs/tex-packer-core/badge.svg)](https://docs.rs/tex-packer-core)

GPU-aware texture atlas core over [`tex-packer-layout`](https://crates.io/crates/tex-packer-layout) (MSRV Rust `1.96`, `#![forbid(unsafe_code)]`).

## Highlights

- **Borrowed zero-copy `PixelView<'a>` across 8-bit, 16-bit & HDR**: Supports `R8`, `Rg8`, `Rgb8`, `Rgba8`, `Bgra8`, `R16`, `Rgba16`, and `Rgba16F` (pure-Rust IEEE-754 binary16 `f16_to_f32` / `f32_to_f16`).
- **Engine-grade PBR sampling**: Linear-light alpha bleeding with configurable threshold, secondary PBR channel silhouette dilation & primary-alpha-weighted mipmap chains (`mask_secondary_channels`), premultiplied alpha, LCM GPU block alignment, and explicit `NormalRotation::{Disallow, SwizzleDirectX, SwizzleOpenGl, Preserve}` conventions with exact `128`/`32768` flat-center symmetry.
- **Ready-to-render geometry, O(1) indexing & animation metadata**: `Atlas::sprite_at`, borrowed `AtlasIndex<'a>` (`Atlas::build_index`), `SpriteView::{uv_quad, trimmed_pivot, trimmed_nine_slice, polygon_mesh}`, tight convex-hull polygon extraction (`PolygonOptions::inflate_px`), first-class `AnimationClip`s, and `ChannelTextureBinding` + `GpuTextureFormat` for exact block-compressed VRAM reporting.
- **Zero-dependency compact binary `TPAT` v1**: `Atlas::to_bytes` / `Atlas::from_bytes` works even under `--no-default-features --target wasm32-unknown-unknown`, alongside optional Native Schema v4 JSON and TexturePacker Hash/Array exporters (`serde` feature).
- **Dynamic GPU `RuntimeAtlas`**: Generational `Handle`, `AtlasUpdate` GPU command stream, lazy in-place `grow_page` (`ResizePage`), entry pinning (`pin`/`unpin`), `BTreeSet`-backed O(k log N) LRU eviction, optional runtime alpha-bleed/premultiply preprocessing, synchronized multi-channel PBR pages, and `WGPU_COPY_BYTES_PER_ROW_ALIGNMENT` row-padding helpers.

## Example

```rust
use tex_packer_core::{
    AlphaMode, Atlas, ChannelSpec, NormalRotation, Options, PixelView, SamplingOptions,
    SpriteInput, UvOrigin,
};

let inputs = [
    SpriteInput::multi("hero")
        .channel("albedo", PixelView::from_rgba8(64, 64, &albedo_bytes)?)
        .channel("normal", PixelView::from_rgba8(64, 64, &normal_bytes)?)
        .pivot(0.5, 1.0)
        .page_group(1),
];

let opts = Options {
    channels: vec![
        ChannelSpec::albedo(),
        ChannelSpec::normal(NormalRotation::SwizzleDirectX),
    ],
    sampling: SamplingOptions::mipmapped(4)
        .with_alpha_bleed(true)
        .with_alpha_mode(AlphaMode::Premultiplied)
        .with_block_align(4),
    ..Default::default()
};

let prepared = Atlas::prepare(&inputs, &opts)?;
let atlas = prepared.layout()?;
let bin_bytes = atlas.to_bytes()?; // zero-dependency TPAT v1 binary
let _quad = atlas.sprite("hero").unwrap().uv_quad(UvOrigin::TopLeft);
let plan = prepared.bind(&atlas)?;
let _albedo_page = plan.render_page(0, 0)?;
```

## Cargo Features

- `default = ["image", "serde"]`
- `image`: Interop with `image::DynamicImage` / `RgbaImage` (`default-features = false`, preserving 16-bit and 32F inputs)
- `serde`: Reversible Native Schema v4 JSON (`Atlas::to_json_pretty` / `Atlas::from_json`) and typed TexturePacker JSON Hash/Array exporters
- `parallel`: Parallel page rendering and layout search via `rayon`
- `polygon-jagua` *(opt-in, MPL-2.0)*: Irregular polygon nesting powered by `jagua-rs 2.0`
- Zero-dependency `TPAT` v1 binary (`Atlas::to_bytes` / `Atlas::from_bytes`) is always enabled, even under `--no-default-features --target wasm32-unknown-unknown`.
