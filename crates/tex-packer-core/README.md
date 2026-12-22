# tex-packer-core

GPU-aware texture atlas core over `tex-packer-layout`: zero-copy borrowed `PixelView<'a>`, synchronized multi-channel PBR sets, GPU sampling (alpha bleeding, premultiplied alpha, area-weighted per-sprite mip chains, LCM block alignment), conservative tight convex-hull polygons, native schema v3 persistence, typed TexturePacker JSON exports, and a generational GPU command-stream `RuntimeAtlas`.

## Example

```rust
use tex_packer_core::{
    AlphaMode, Atlas, ChannelSpec, Options, PixelView, SamplingOptions, SpriteInput,
};

let inputs = [
    SpriteInput::multi("hero")
        .channel("albedo", PixelView::from_rgba8(64, 64, &albedo_bytes)?)
        .channel("normal", PixelView::from_rgba8(64, 64, &normal_bytes)?),
];

let opts = Options {
    channels: vec![
        ChannelSpec::albedo(),
        ChannelSpec::normal(NormalRotation::Disallow),
    ],
    sampling: SamplingOptions::mipmapped(4)
        .with_alpha_bleed(true)
        .with_alpha_mode(AlphaMode::Premultiplied)
        .with_block_align(4),
    ..Default::default()
};

let prepared = Atlas::prepare(&inputs, &opts)?;
let atlas = prepared.layout()?;
let albedo_page = prepared.render_page(&atlas, 0, 0)?;
```

## Cargo Features

- `default = ["image", "serde"]`
- `image`: Interop with `image::DynamicImage` / `RgbaImage` (`default-features = false`)
- `serde`: Reversible native schema v3 JSON (`Atlas::to_json_pretty` / `Atlas::from_json`) and typed TexturePacker JSON Hash/Array exporters
- `parallel`: Parallel page rendering and layout search via `rayon`
- `polygon-jagua` *(opt-in, MPL-2.0)*: Irregular polygon nesting powered by `jagua-rs 2.0`
