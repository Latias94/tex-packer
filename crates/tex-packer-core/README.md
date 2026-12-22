# tex-packer-core

GPU-aware texture atlas core over `tex-packer-layout` (MSRV Rust 1.96): zero-copy borrowed `PixelView<'a>` across 8-bit, 16-bit (`R16`, `Rgba16`), and HDR half-float (`Rgba16F`), synchronized multi-channel PBR sets, linear-light alpha bleeding & secondary-channel silhouette masking, DirectX/OpenGL/Preserve tangent-normal rotation conventions, `SpriteView` UV/pivot/polygon-mesh helpers, first-class `AnimationClip`s, Native Schema v4 JSON, zero-dependency compact binary **`TPAT` v1**, and a generational multi-channel LRU `RuntimeAtlas` with in-place growth & `wgpu` 256-byte alignment.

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
let albedo_page = plan.render_page(0, 0)?;
```

## Cargo Features

- `default = ["image", "serde"]`
- `image`: Interop with `image::DynamicImage` / `RgbaImage` (`default-features = false`, preserving 16-bit and 32F inputs)
- `serde`: Reversible Native Schema v4 JSON (`Atlas::to_json_pretty` / `Atlas::from_json`) and typed TexturePacker JSON Hash/Array exporters
- `parallel`: Parallel page rendering and layout search via `rayon`
- `polygon-jagua` *(opt-in, MPL-2.0)*: Irregular polygon nesting powered by `jagua-rs 2.0`
- Zero-dependency `TPAT` v1 binary (`Atlas::to_bytes` / `Atlas::from_bytes`) is always enabled, even under `--no-default-features --target wasm32-unknown-unknown`.
