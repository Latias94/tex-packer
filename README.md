# tex-packer

[![CI](https://github.com/Latias94/tex-packer/actions/workflows/ci.yml/badge.svg)](https://github.com/Latias94/tex-packer/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/tex-packer-core.svg)](https://crates.io/crates/tex-packer-core)
[![docs.rs](https://docs.rs/tex-packer-core/badge.svg)](https://docs.rs/tex-packer-core)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

A deterministic, GPU-aware texture atlas toolchain for Rust (`0.7.x` architecture): zero-dependency `#![no_std]` 2D layout kernel, 8/16-bit & HDR PBR compositing core, dynamic runtime GPU atlas, declarative incremental compiler, CLI, and `wgpu` desktop Inspector.

![tex-packer Desktop Inspector packing 120 sprites at 94.92% fill efficiency in 47 ms](screenshots/gui-overview.png)

## Why `tex-packer`?

Most sprite packers treat texture atlasing as a 2D bin-packing puzzle and leave GPU edge artifacts, normal-map lighting inversions, mipmap bleeding, multi-page animation splits, and runtime glyph cache invalidation to engine glue code. `tex-packer` solves the full stack with strict crate boundaries and zero-guesswork defaults:

- **Zero-guesswork presets & live diagnostics**: Run `tex-packer advise ./sprites` or pick from 6 engine-contract presets (`quad-2d`, `sprite-2d`, `pixel-art`, `mip-2d`, `pbr-multi`, `fast-dev`) instead of tuning 25 interacting knobs.
- **Engine-grade GPU sampling & PBR fidelity**: Linear-light alpha bleeding with configurable threshold, secondary PBR silhouette dilation + primary-alpha-weighted mipmaps (`Albedo` + `Normal` + `ORM` + `Emissive`), explicit `DirectX` / `OpenGL` / `Preserve` 90° normal rotation conventions with exact `128`/`32768` flat-center symmetry, and 16-bit (`R16`, `Rgba16`) + HDR half-float (`Rgba16F`) pipelines.
- **Native GPU delivery & zero-dep runtime loading**: Single-file **KTX2 v2.0 `Texture2DArray`** with pure-Rust deterministic **BC4 / BC5 / BC6H / BC7** block compression, typed Rust `SpriteId` + `AnimationId` codegen, and a zero-dependency compact binary **`TPAT` v1** format that decodes directly on `wasm32-unknown-unknown`.
- **Co-page flipbooks & runtime glyph growth**: Keep animation frames together on one page (`page_group`), look up sprites/bindings in O(1) via `AtlasIndex` / `Atlas::sprite_at`, and lazily grow runtime CJK glyph or streaming PBR atlases in place (`512² → 1024² → 2048²`) with entry pinning (`pin`/`unpin`), O(k log N) LRU eviction, and zero stale gap ghosts.

![tex-packer Inspector showing multi-channel PBR, 4-level mipmaps, pixel-exact deduplication, and tight convex-hull polygon overlays](screenshots/gui-pbr-polygons.png)

## Choose the Right Crate

| Crate | Best For | MSRV | Default Deps | Docs |
| --- | --- | --- | --- | --- |
| [`tex-packer-layout`](crates/tex-packer-layout) | Embedding pure `#![no_std]` + `alloc` 2D offline packing or dynamic allocators (`wasm32` / engine core) | `1.96` | **0** | [docs.rs](https://docs.rs/tex-packer-layout) |
| [`tex-packer-core`](crates/tex-packer-core) | In-memory 8/16-bit/HDR PBR packing, mipmaps, polygons, `TPAT` binary loading, or `RuntimeAtlas` | `1.96` | `image`, `serde` *(both optional)* | [docs.rs](https://docs.rs/tex-packer-core) |
| [`tex-packer-pipeline`](crates/tex-packer-pipeline) | Custom Rust build scripts (`build.rs`) or asset tools over `atlas.toml`, KTX2/BCn, Aseprite, and BLAKE3 caching | `1.98` | Pipeline stack | [docs.rs](https://docs.rs/tex-packer-pipeline) |
| [`tex-packer-cli`](crates/tex-packer-cli) | CI / local asset compilation (`advise`, `init`, `check`, `build`, `pack`, `watch`, `inspect`, `diff`, `codegen`, `unpack`, `bench`) | `1.98` | Binary (`tex-packer`) | [crates.io](https://crates.io/crates/tex-packer-cli) |
| [`tex-packer-gui`](crates/tex-packer-gui) | Interactive `egui`/`eframe 0.38` (`wgpu`) Atlas Inspector & `atlas.toml` project editor | `1.98` | Binary (`tex-packer-gui`) | [crates.io](https://crates.io/crates/tex-packer-gui) |

Architecture flows strictly downward (`layout → core → pipeline → cli & gui`) and is CI-enforced by [`tools/check_boundaries.py`](tools/check_boundaries.py).

## Choose a Preset (or Let `advise` Pick)

| Preset | Renderer Contract | Rotation / Trim | Sampling & Output |
| --- | --- | --- | --- |
| `quad-2d` | Bevy `TextureAtlasLayout`, Godot `AtlasTexture`, simple upright quad batchers | Upright, untrimmed | Anti-fringe bleed, 1 mip, PNG + Native v4 JSON |
| `sprite-2d` | PixiJS, Phaser, custom UV runtimes supporting 90° rotated UVs & trim offsets | 90° CW + trim + dedup | Anti-fringe bleed, 1 mip, PNG + TP-Array |
| `pixel-art` | Nearest-neighbor retro / pixel art | Upright, untrimmed | Bleed off, 1 mip, crisp edges, PNG |
| `mip-2d` | Zoomable 2D / 2.5D / HD-2D sprites | Configurable | 4-level per-sprite mips, 4 px extrude, 4×4 block align, POT KTX2 |
| `pbr-multi` | Multi-channel PBR (`Albedo` + `Normal` + `ORM`) | Normal rotation safe | Shared layout, silhouette-masked PBR mips, 4×4 align, KTX2 |
| `fast-dev` | Fast local watch / iteration | Preserves your contract | `Search::Fast` + incremental UV-stable BLAKE3 cache + fast PNG |

## Quickstart

### 1. CLI Workflow

```bash
# Install from crates.io (Rust 1.98+) or grab prebuilt binaries from GitHub Releases
cargo install tex-packer-cli

# Analyze a sprite folder and write a tailored atlas.toml automatically
tex-packer advise ./sprites --write atlas.toml

# Or start from an explicit engine-contract preset
tex-packer init atlas.toml --sprites ./sprites --output ./dist --preset quad-2d

# Validate manifest, inputs, and layout with ZERO disk writes (ideal for CI preflight)
tex-packer check atlas.toml

# Compile textures + metadata with BLAKE3 caching and transactional publishing
tex-packer build atlas.toml

# Ad-hoc pack: zero-config auto mode OR GPU-compressed KTX2 Texture2DArray + TPAT binary + Rust bindings
tex-packer pack ./sprites -o ./dist --auto
tex-packer pack ./sprites -o ./dist --texture ktx2 --fixed-size --texture-array --compression auto --metadata native,binary,rust

# Live debounced incremental rebuilds on asset or manifest edits
tex-packer watch atlas.toml

# Inspect metrics (JSON or .atlas.bin), gate CI diffs (exit code 2 on change), codegen, unpack, or bench
tex-packer inspect ./dist/atlas.atlas.bin --sprites
tex-packer diff ./baseline/atlas.atlas.bin ./dist/atlas.atlas.bin --fail-on-change
tex-packer codegen ./dist/atlas.atlas.bin -o ./src/atlas_ids.rs
tex-packer unpack ./dist/atlas.atlas.bin -o ./extracted
tex-packer bench ./sprites
```

<details>
<summary>Example <code>atlas.toml</code> (PBR + HDR Emissive + KTX2 Texture2DArray + Pure-Rust BCn + Co-page Groups + Rules)</summary>

```toml
version = 1

[atlas]
name = "characters"
max_width = 2048
max_height = 2048
fixed_size = true
shape = "power-of-two"
allow_rotation = true
trim = true
deduplicate = true
extract_polygons = true
polygon_inflate = 0.5
gap = 4
extrude = 2
align = 4
search = "thorough"

[[sources]]
root = "sprites"
key_mode = "relative-stem"
page_group_mode = "parent-dir" # keeps flipbook folders on one atlas page

[[sprite_rules]]
match = "chars/*"
pivot = [0.5, 1.0]

[[channels]]
name = "albedo"
semantic = "albedo"
format = "rgba8"

[[channels]]
name = "normal"
semantic = "normal-directx" # or "normal-opengl" / "normal-preserve" / "normal" (disallow rotation)
format = "rgba8"
suffix = "_n"

[[channels]]
name = "emissive"
semantic = "emissive"
format = "rgba16f" # HDR bloom energy > 1.0 -> auto-encodes as BC6H in KTX2
suffix = "_e"

[sampling]
mip_levels = 4
alpha_bleed = true
mask_secondary_channels = true # dilate & mip-weight secondary PBR channels by albedo silhouette
premultiplied_alpha = false    # enable only when your shader blends ONE, ONE_MINUS_SRC_ALPHA
gutter_mode = "clamp"

[output]
dir = "dist"
texture = "ktx2"
texture_array = true    # single Texture2DArray KTX2 file per channel
compression = "auto"    # pure-Rust BC7 (albedo), BC5 (normal), BC4 (R8/R16), BC6H (HDR)
compression_effort = "balanced"
metadata = ["native", "binary", "rust"]

[build]
mode = "incremental"
cache_dir = ".tex-packer-cache"
```

</details>

### 2. Desktop Inspector (GUI)

```bash
cargo install tex-packer-gui
# or run directly from the workspace against a sprite folder or atlas.toml:
cargo run -p tex-packer-gui --release -- ./sprites
```

### 3. Rust Library APIs

#### Pure Zero-Dependency `#![no_std]` Layout (`tex-packer-layout`)

```rust
use tex_packer_layout::{Extent, LayoutItem, LayoutOptions, PageConstraint, Search, pack};

let items = [
    LayoutItem::from_extent(0, Extent::new(128, 64)?).with_page_group(1),
    LayoutItem::from_extent(1, Extent::new(64, 64)?).with_page_group(1),
];
let opts = LayoutOptions {
    page: PageConstraint::fit_within(Extent::new(1024, 1024)?).power_of_two(),
    search: Search::Thorough,
    ..Default::default()
};
let plan = pack(&items, &opts)?;
assert_eq!(plan.pages().len(), 1);
```

#### Offline Multi-Channel PBR, Geometry Helpers & Zero-Dep `TPAT` Binary (`tex-packer-core`)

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

// Compact zero-dependency TPAT v1 binary (decodes under --no-default-features & wasm32)
let bin_bytes = atlas.to_bytes()?;
let decoded = Atlas::from_bytes(&bin_bytes)?;

// Ready-to-render UV quad & triangulated mesh helpers
let sv = decoded.sprite("hero").unwrap();
let _uv_quad = sv.uv_quad(UvOrigin::TopLeft);
let _mesh = sv.polygon_mesh(UvOrigin::TopLeft, sv.trimmed_pivot());

// Bind once, render pages/channels without re-validating
let plan = prepared.bind(&atlas)?;
let _albedo_page = plan.render_page(0, 0)?;
```

#### Dynamic GPU Runtime Atlas (`tex-packer-core::runtime`)

See the complete runnable `wgpu` staging-buffer reference in [`crates/tex-packer-core/examples/wgpu_runtime_atlas.rs`](crates/tex-packer-core/examples/wgpu_runtime_atlas.rs).

```rust
use tex_packer_core::runtime::{
    AtlasUpdate, RuntimeAtlas, RuntimeAtlasOptions, WGPU_COPY_BYTES_PER_ROW_ALIGNMENT,
    align_upload_rows,
};
use tex_packer_core::{Extent, PixelView};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Lazy in-place CJK glyph atlas growing 64x64 -> 256x256 without invalidating handles
    let mut rt = RuntimeAtlas::new(RuntimeAtlasOptions::glyph_atlas(
        Extent::new(64, 64)?,
        Extent::new(256, 256)?,
    ))?;

    rt.begin_frame(1);
    let handle = rt.insert_keyed("U+4E00", PixelView::from_r8(32, 32, &[255u8; 32 * 32])?)?;
    rt.touch(handle);
    for cmd in rt.drain_updates() {
        match cmd {
            AtlasUpdate::CreatePage { page, size, channel_count, .. } => {
                println!("create {page:?} {size:?} x{channel_count} ch");
            }
            AtlasUpdate::ResizePage { page, old_size, new_size, .. } => {
                println!("copy top-left {old_size:?} -> {new_size:?} for {page:?}");
            }
            AtlasUpdate::Upload { page, channel_index, rect, pixels } => {
                let (_aligned, bpr) = align_upload_rows(
                    pixels.bytes(),
                    pixels.width(),
                    pixels.height(),
                    pixels.format().bytes_per_pixel(),
                    WGPU_COPY_BYTES_PER_ROW_ALIGNMENT,
                )?;
                println!("upload {page:?}[ch{channel_index}] {rect:?} (bpr={bpr})");
            }
            AtlasUpdate::Copy { .. }
            | AtlasUpdate::Clear { .. }
            | AtlasUpdate::DestroyPage { .. } => {}
        }
    }
    // Evict entries idle for >= 10 frames once GPU fence 7 retires
    rt.begin_frame(20);
    let evicted = rt.evict_lru(8, 10, 7);
    assert_eq!(evicted, vec![handle]);
    assert_eq!(rt.advance_fence(7), 1);
    Ok(())
}
```

## Engine Integration Cheatsheet

| Engine / API | UV Origin | Tangent Normal Rotation | Recommended Output |
| --- | --- | --- | --- |
| `wgpu` / Vulkan / DirectX / Metal | `UvOrigin::TopLeft` | `NormalRotation::SwizzleDirectX` (`+Y` down) or `Disallow` | KTX2 `Texture2DArray` + BC7/BC5/BC6H + `TPAT` `.atlas.bin` |
| OpenGL / WebGL | `UvOrigin::BottomLeft` | `NormalRotation::SwizzleOpenGl` (`+Y` up) or `Disallow` | KTX2 or PNG + Native v4 JSON / `TPAT` |
| Bevy / Godot (2D quads) | `UvOrigin::TopLeft` | `NormalRotation::Disallow` (`quad-2d` preset) | PNG + Native v4 JSON (or `codegen` `SpriteId`) |
| PixiJS / Phaser | `UvOrigin::TopLeft` | `sprite-2d` preset | PNG + `tp-array` / `tp-hash` |

## Documentation & Schemas

- [Architecture Decision Record (ADR-0001)](docs/adr/0001-v0-4-rebirth-architecture.md)
- [Migration Guide: v0.3 → v0.4](docs/migrations/v0.4.md)
- [Release Runbook](docs/releasing.md)
- [Changelog & Upgrade Guides](CHANGELOG.md)
- JSON Schemas: [Native v4](schemas/tex-packer-atlas-document-v4.schema.json) · [TexturePacker Hash](schemas/tex-packer-atlas-hash.schema.json) · [TexturePacker Array](schemas/tex-packer-atlas-array.schema.json)

## Verification Gates

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
cargo nextest run --workspace --all-features
cargo test --doc --workspace --all-features
cargo check -p tex-packer-layout --no-default-features --target wasm32-unknown-unknown
cargo check -p tex-packer-core --no-default-features --target wasm32-unknown-unknown
python3 tools/check_boundaries.py
```

## License

Dual-licensed under MIT or Apache-2.0 at your option. The strictly opt-in `tex-packer-core/polygon-jagua` feature pulls `jagua-rs` (MPL-2.0) only when explicitly enabled.
