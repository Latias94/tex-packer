# tex-packer

A deterministic, GPU-aware texture atlas compiler, zero-dependency `#![no_std]` 2D packing kernel, dynamic runtime GPU atlas allocator, CLI, and desktop Inspector for Rust (`0.6.x` architecture).

![tex-packer Desktop Inspector packing 120 sprites at 94.92% fill efficiency in 47 ms](screenshots/gui-overview.png)

## Highlights

- **Zero-dependency `#![no_std]` layout kernel (`tex-packer-layout`)**: Compiles cleanly to `wasm32-unknown-unknown` with zero default runtime dependencies (MSRV Rust 1.96), hard `PageConstraint::limit` enforcement, co-page affinity groups (`page_group`), monotonic deterministic offline tiers (`Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`), and token-owned dynamic 2D allocators (`BucketedShelf`, `SplitTreeGuillotine`, `QuadtreeBuddy`) with in-place zero-invalidation `grow()`.
- **Engine-ready PBR compositing, 16-bit/HDR & `RuntimeAtlas` (`tex-packer-core`)**: Zero-copy borrowed `PixelView<'a>` across 8-bit, 16-bit (`R16`, `Rgba16`), and HDR half-float (`Rgba16F` with pure-Rust IEEE-754 `f16`); synchronized multi-channel PBR sets (`albedo`, `normal`, `orm`, `emissive`) with masked secondary-channel dilation & primary-alpha-weighted mip chains; explicit DirectX / OpenGL / Preserve tangent-normal rotation conventions (exact 128/32768 flat-center symmetry); `SpriteView` UV quads, trimmed pivot, nine-slice & triangulated tight-polygon meshes; first-class `AnimationClip`s; zero-dependency compact binary **`TPAT` v1** persistence (`Atlas::to_bytes` / `from_bytes`, available even under `--no-default-features` & `wasm32`); and a generational `RuntimeAtlas` supporting in-place page growth, frame-clock LRU eviction, synchronized multi-channel PBR pages, and `wgpu` 256-byte row alignment.
- **Declarative incremental compiler, GPU block compression & Aseprite (`tex-packer-pipeline`)**: Strict `atlas.toml` manifests (`#[serde(deny_unknown_fields)]`), 6 engine-contract-honest presets (`quad-2d`, `sprite-2d`, `pixel-art`, `mip-2d`, `pbr-multi`, `fast-dev`), deterministic asset diagnostics (`advise`), per-sprite `[[sprite_rules]]` globs + `<stem>.meta.toml` sidecars, Android `.9.png` auto-parsing, uniform sprite-sheet grid slicing, pure-Rust zero-unsafe Aseprite (`.ase`/`.aseprite`) reader, BLAKE3 content-addressed caching, UV-stable incremental builds, single-file **KTX2 v2.0 `Texture2DArray`** with pure-Rust deterministic **BC4 / BC5 / BC6H / BC7** block compression (plus optional `toktx` UASTC/ASTC4×4 bridge), zero-dependency Rust binding generation (`SpriteId` + `AnimationId`), atlas unpacking, `AtlasDiff`, and transactional publishing.
- **Unified CLI & `wgpu` Desktop Inspector (`tex-packer-cli`, `tex-packer-gui`)**: Both frontends execute the exact same `tex-packer-pipeline` workflow—`advise`, `init`, `check`, `build`, `pack`, `watch`, `inspect`, `diff`, `codegen`, `unpack`, and `bench` on the CLI, plus a progressive-disclosure `egui`/`eframe 0.38` desktop inspector with live Asset Advisor, KTX2 `Texture2DArray` / BCn controls, Co-page Group / Pivot / Nine-Slice / Tight Polygon / Dedup Alias overlays, and an Animations inspector.

![tex-packer Inspector showing multi-channel PBR, 4-level mipmaps, pixel-exact deduplication, and tight convex-hull polygon overlays](screenshots/gui-pbr-polygons.png)

## Workspace Crates

| Crate | Role | MSRV | Key Guarantees |
| --- | --- | --- | --- |
| [`tex-packer-layout`](crates/tex-packer-layout) | `#![no_std]` + `alloc` 2D geometry, offline packing & dynamic allocators | `1.96` | Zero default runtime deps, `wasm32` ready, co-page groups, monotonic deterministic `Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`, opaque `AllocToken` + in-place `grow()` |
| [`tex-packer-core`](crates/tex-packer-core) | Borrowed compositing, 16-bit/HDR PBR channels, GPU sampling, polygons, `TPAT` & `RuntimeAtlas` | `1.96` | Zero-copy `PixelView<'a>`, feature-gated `image` / `serde` / `parallel` / `polygon-jagua`, Native v4 JSON + zero-dep `TPAT` v1 binary, LRU & multi-channel `RuntimeAtlas` |
| [`tex-packer-pipeline`](crates/tex-packer-pipeline) | Shared offline asset compiler | `1.98` | Strict `atlas.toml`, Aseprite / `.9.png` / grid / rules / sidecars, BLAKE3 cache, PNG / WebP / KTX2 v2.0 (`Texture2DArray` + pure-Rust BC4/BC5/BC6H/BC7), Rust codegen, unpacker, transactional publishing |
| [`tex-packer-cli`](crates/tex-packer-cli) | Thin CLI over `tex-packer-pipeline` | `1.98` | `advise`, `init`, `check`, `build`, `pack`, `watch`, `inspect`, `diff`, `codegen`, `unpack`, `bench`; CLI flags always override TOML; `--dry-run` / `check` never write to disk |
| [`tex-packer-gui`](crates/tex-packer-gui) | Desktop Atlas Inspector & Project Editor | `1.98` | `egui`/`eframe 0.38` (`wgpu`), opens/saves `atlas.toml` & folders, `Arc`-shared assets, cancellable debounced jobs, Co-page Group / Pivot / Nine-Slice / Polygon overlays |

## Quickstart

### 1. CLI Workflow

```bash
# Install the CLI (Rust 1.98+)
cargo install tex-packer-cli

# Inspect your sprite folder and generate a tailored atlas.toml automatically
tex-packer advise ./sprites --write atlas.toml

# Or start from an explicit engine-contract preset
# (`quad-2d` for Bevy/Godot-safe upright quads, `sprite-2d`, `pixel-art`, `mip-2d`, `pbr-multi`, `fast-dev`)
tex-packer init atlas.toml --sprites ./sprites --output ./dist --preset quad-2d

# Validate manifest, inputs, and packing layout with ZERO disk writes
tex-packer check atlas.toml

# Build textures + metadata with BLAKE3 caching
tex-packer build atlas.toml

# Zero-config ad-hoc pack or GPU-compressed KTX2 Texture2DArray + TPAT binary + Rust bindings
tex-packer pack ./sprites -o ./dist --auto
tex-packer pack ./sprites -o ./dist --texture ktx2 --fixed-size --texture-array --compression auto --metadata native,binary,rust

# Live debounced incremental rebuilds while editing assets or atlas.toml
tex-packer watch atlas.toml

# Inspect metrics (JSON or `.atlas.bin`), diff builds (exit code 2 on change), generate bindings, unpack, or benchmark
tex-packer inspect ./dist/atlas.atlas.bin --sprites
tex-packer diff ./baseline/atlas.atlas.bin ./dist/atlas.atlas.bin --fail-on-change
tex-packer codegen ./dist/atlas.atlas.bin -o ./src/atlas_ids.rs
tex-packer unpack ./dist/atlas.atlas.bin -o ./extracted
tex-packer bench ./sprites
```

<details>
<summary>Example <code>atlas.toml</code> (Multi-channel PBR + HDR Emissive + KTX2 Texture2DArray + BCn + Aseprite/Rules)</summary>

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
page_group_mode = "parent-dir" # keeps flipbook folders on one page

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
mask_secondary_channels = true # dilate & mip-weight PBR channels by albedo silhouette
premultiplied_alpha = false    # enable only if your shader blends with ONE, ONE_MINUS_SRC_ALPHA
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
# Launch directly against a sprite folder or existing atlas.toml
cargo run -p tex-packer-gui --release -- ./sprites
```

### 3. Rust Library APIs

#### Pure Zero-Dependency Layout (`tex-packer-layout`)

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

#### Offline Multi-Channel PBR + GPU Sampling + Compact Binary (`tex-packer-core`)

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
let bin_bytes = atlas.to_bytes()?; // zero-dependency TPAT v1 binary (works on wasm32)
let sv = atlas.sprite("hero").unwrap();
let uv_quad = sv.uv_quad(UvOrigin::TopLeft);
let plan = prepared.bind(&atlas)?;
let albedo_page = plan.render_page(0, 0)?; // validated once, reused across pages/channels
```

#### Dynamic GPU Runtime Atlas (`tex-packer-core::runtime`)

See the full reference `wgpu` staging-buffer bridge in [`crates/tex-packer-core/examples/wgpu_runtime_atlas.rs`](crates/tex-packer-core/examples/wgpu_runtime_atlas.rs).

```rust
use tex_packer_core::runtime::{
    AtlasUpdate, RuntimeAtlas, RuntimeAtlasOptions, WGPU_COPY_BYTES_PER_ROW_ALIGNMENT,
    align_upload_rows,
};
use tex_packer_core::{Extent, PixelView};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Lazy in-place CJK glyph atlas growing 64x64 -> 256x256 without invalidating handles!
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
    // Evict cold entries idle for >= 10 frames once GPU fence 7 finishes.
    rt.begin_frame(20);
    let evicted = rt.evict_lru(8, 10, 7);
    assert_eq!(evicted, vec![handle]);
    assert_eq!(rt.advance_fence(7), 1);
    Ok(())
}
```

## Documentation & Schemas

- [Architecture Decision Record (ADR-0001)](docs/adr/0001-v0-4-rebirth-architecture.md)
- [Migration Guide: v0.3 → v0.4](docs/migrations/v0.4.md)
- [Release Runbook](docs/releasing.md)
- [Changelog](CHANGELOG.md)
- JSON Schemas: [Native v4](schemas/tex-packer-atlas-document-v4.schema.json) · [TexturePacker Hash](schemas/tex-packer-atlas-hash.schema.json) · [TexturePacker Array](schemas/tex-packer-atlas-array.schema.json)

## Verification Gates

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo nextest run --workspace --all-features
cargo check -p tex-packer-layout --no-default-features --target wasm32-unknown-unknown
cargo check -p tex-packer-core --no-default-features --target wasm32-unknown-unknown
python3 tools/check_boundaries.py
```

## License

Dual-licensed under MIT or Apache-2.0 at your option. The strictly opt-in `tex-packer-core/polygon-jagua` feature pulls `jagua-rs` (MPL-2.0) only when explicitly enabled.
