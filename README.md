# tex-packer

A deterministic, GPU-aware texture atlas compiler, zero-dependency `#![no_std]` 2D packing kernel, dynamic runtime GPU atlas allocator, CLI, and desktop Inspector for Rust (`0.5.x` architecture).

![tex-packer Desktop Inspector packing 120 sprites at 94.92% fill efficiency in 47 ms](screenshots/gui-overview.png)

## Highlights

- **Zero-dependency `#![no_std]` layout kernel (`tex-packer-layout`)**: Compiles cleanly to `wasm32-unknown-unknown` with zero default runtime dependencies, hard `PageConstraint::limit` enforcement, monotonic deterministic offline tiers (`Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`), and token-owned dynamic 2D allocators (`BucketedShelf`, `SplitTreeGuillotine`, `QuadtreeBuddy`).
- **GPU-ready pixel compositing & PBR channels (`tex-packer-core`)**: Zero-copy borrowed `PixelView<'a>`, synchronized multi-channel PBR sets (`albedo`, `normal`, `orm`, `emissive`) with joint deduplication and tangent-normal rotation safety, `ColorSrgb`-scoped alpha bleeding and premultiplied alpha, exact area-weighted per-sprite mip chains, LCM 4×4/8×8 GPU block alignment, conservative tight convex-hull polygons (plus opt-in `polygon-jagua` irregular nesting), and a generational `RuntimeAtlas` GPU command stream.
- **Declarative incremental compiler & Asset Advisor (`tex-packer-pipeline`)**: Strict `atlas.toml` manifests (`#[serde(deny_unknown_fields)]`), 6 engine-contract-honest presets (`quad-2d`, `sprite-2d`, `pixel-art`, `mip-2d`, `pbr-multi`, `fast-dev`), deterministic asset diagnostics (`advise`), BLAKE3 content-addressed caching, UV-stable incremental builds, PNG / lossless WebP / uncompressed **KTX2 v2.0** (pre-baked artifact-free per-sprite mip chains ready for direct GPU upload or `toktx --uastc` compression), `AtlasDiff`, and transactional publishing.
- **Unified CLI & `wgpu` Desktop Inspector (`tex-packer-cli`, `tex-packer-gui`)**: Both frontends execute the exact same `tex-packer-pipeline` workflow—`advise`, `init`, `check`, `build`, `pack`, `watch`, `inspect`, `diff`, and `bench` on the CLI, plus a progressive-disclosure `egui`/`eframe 0.38` desktop inspector with a live Asset Advisor card and multi-channel, mip-level, deduplication alias, and tight-polygon overlays.

![tex-packer Inspector showing multi-channel PBR, 4-level mipmaps, pixel-exact deduplication, and tight convex-hull polygon overlays](screenshots/gui-pbr-polygons.png)

## Workspace Crates

| Crate | Role | Key Guarantees |
| --- | --- | --- |
| [`tex-packer-layout`](crates/tex-packer-layout) | `#![no_std]` + `alloc` 2D geometry, offline packing & dynamic allocators | Zero default runtime deps, `wasm32` ready, bit-identical deterministic `Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`, opaque `AllocToken` ownership |
| [`tex-packer-core`](crates/tex-packer-core) | Borrowed compositing, PBR channels, GPU sampling, polygons & `RuntimeAtlas` | Zero-copy `PixelView<'a>`, feature-gated `image` / `serde` / `parallel` / `polygon-jagua`, native v3 & TexturePacker JSON, fence-deferred GPU updates |
| [`tex-packer-pipeline`](crates/tex-packer-pipeline) | Shared offline asset compiler | Strict `atlas.toml`, deterministic discovery, BLAKE3 cache, incremental UV stability, PNG / WebP / KTX2 v2.0, `AtlasDiff`, transactional publishing |
| [`tex-packer-cli`](crates/tex-packer-cli) | Thin CLI over `tex-packer-pipeline` | `init`, `check`, `build`, `pack`, `watch`, `inspect`, `diff`, `bench`; CLI flags always override TOML; `--dry-run` / `check` never write to disk |
| [`tex-packer-gui`](crates/tex-packer-gui) | Desktop Atlas Inspector & Project Editor | `egui`/`eframe 0.38` (`wgpu`), opens/saves `atlas.toml` & folders, `Arc`-shared assets, cancellable debounced jobs, O(1) GPU tiled checkerboard |

## Quickstart

### 1. CLI Workflow

```bash
# Install the CLI (Rust 1.96+)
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

# Zero-config ad-hoc pack (or pass `--preset` + explicit overrides)
tex-packer pack ./sprites -o ./dist --auto
tex-packer pack ./sprites -o ./dist --preset mip-2d --no-rotation --texture png

# Live debounced incremental rebuilds while editing assets or atlas.toml
tex-packer watch atlas.toml

# Inspect metrics, diff two builds (CI exit code 2 on change), or benchmark search tiers
tex-packer inspect ./dist/atlas.json --sprites
tex-packer diff ./baseline/atlas.json ./dist/atlas.json --fail-on-change
tex-packer bench ./sprites
```

<details>
<summary>Example <code>atlas.toml</code> (Multi-channel PBR + KTX2 + Incremental Cache)</summary>

```toml
version = 1

[atlas]
name = "characters"
max_width = 2048
max_height = 2048
shape = "power-of-two"
allow_rotation = true
trim = true
deduplicate = true
extract_polygons = true
gap = 4
extrude = 2
align = 4
search = "thorough"

[[sources]]
root = "sprites"
key_mode = "relative-stem"

[[channels]]
name = "albedo"
semantic = "albedo"
format = "rgba8"

[[channels]]
name = "normal"
semantic = "normal"
format = "rgb8"
suffix = "_n"

[sampling]
mip_levels = 4
alpha_bleed = true
premultiplied_alpha = false # enable only if your shader blends with ONE, ONE_MINUS_SRC_ALPHA
gutter_mode = "clamp"

[output]
dir = "dist"
texture = "ktx2" # uncompressed KTX2 v2.0 with per-sprite mip chains (direct GPU upload or toktx input)
metadata = ["native", "tp-array"]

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
    LayoutItem::from_extent(0, Extent::new(128, 64)?),
    LayoutItem::from_extent(1, Extent::new(64, 64)?),
];
let opts = LayoutOptions {
    page: PageConstraint::fit_within(Extent::new(1024, 1024)?).power_of_two(),
    search: Search::Thorough,
    ..Default::default()
};
let plan = pack(&items, &opts)?;
assert_eq!(plan.pages().len(), 1);
```

#### Offline Multi-Channel PBR + GPU Sampling (`tex-packer-core`)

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
    channels: vec![ChannelSpec::albedo(), ChannelSpec::normal(false)],
    sampling: SamplingOptions::mipmapped(4)
        .with_alpha_bleed(true)
        .with_alpha_mode(AlphaMode::Premultiplied)
        .with_block_align(4),
    ..Default::default()
};

let prepared = Atlas::prepare(&inputs, &opts)?;
let atlas = prepared.layout()?;
let plan = prepared.bind(&atlas)?;
let albedo_page = plan.render_page(0, 0)?; // validated once, reused across pages/channels
```

#### Dynamic GPU Runtime Atlas (`tex-packer-core::runtime`)

```rust
use tex_packer_core::runtime::{AtlasUpdate, RuntimeAtlas, RuntimeAtlasOptions};
use tex_packer_core::{DynamicAllocatorKind, Extent, PixelView};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut rt = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: Extent::new(1024, 1024)?,
        allocator: DynamicAllocatorKind::BucketedShelf,
        ..Default::default()
    })?;

    let rgba = [255u8; 32 * 32 * 4];
    let handle = rt.insert_keyed("glyph_A", PixelView::from_rgba8(32, 32, &rgba)?)?;
    for cmd in rt.drain_updates() {
        match cmd {
            AtlasUpdate::CreatePage { page, size, .. } => println!("create {page:?} {size:?}"),
            AtlasUpdate::Upload { page, rect, pixels } => {
                println!("upload {page:?} {rect:?} {:?}", pixels.size());
            }
            AtlasUpdate::Copy { .. }
            | AtlasUpdate::Clear { .. }
            | AtlasUpdate::DestroyPage { .. } => {
                // A GPU backend should apply these in order too.
            }
        }
    }
    // Simulate a submission that reads this entry and completes at fence 7.
    assert!(rt.evict(handle, 7));
    assert!(rt.resolve(handle).is_none());
    assert_eq!(rt.advance_fence(6), 0);
    assert_eq!(rt.advance_fence(7), 1);
    Ok(())
}
```

## Documentation & Schemas

- [Architecture Decision Record (ADR-0001)](docs/adr/0001-v0-4-rebirth-architecture.md)
- [Migration Guide: v0.3 → v0.4](docs/migrations/v0.4.md)
- [Release Runbook](docs/releasing.md)
- [Changelog](CHANGELOG.md)
- JSON Schemas: [Native v3](schemas/tex-packer-atlas-document-v3.schema.json) · [TexturePacker Hash](schemas/tex-packer-atlas-hash.schema.json) · [TexturePacker Array](schemas/tex-packer-atlas-array.schema.json)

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
