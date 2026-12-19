# Changelog

All notable changes to `tex-packer` are documented in this file. The project follows `0.x` minor releases.

## v0.5.0 - 2026-12-19

`v0.5.0` hardens filesystem safety, packing correctness, mipmap edge fidelity, dynamic allocator & runtime handle ownership, and multi-page rendering performance.

### Fixed

- **Publish & Cache Safety (`tex-packer-pipeline`, `tex-packer-cli`)**:
  - Unified `--save-manifest` into `execute_build_with_manifest` so manifest outputs share preflight input-overwrite detection and transactional rollback with atlas outputs (preventing source PNG overwrites).
  - Subtracted active inputs, planned outputs, and saved manifests from stale-artifact cleanup so a previously generated output reused as an input is never deleted.
  - Rejected existing directories and non-regular files (including symlinks) at any output or cache target during both preflight (`check`/`--dry-run`) and transactional commit.
  - Added 32-byte BLAKE3 payload integrity verification to cached page blobs so truncated or corrupt blobs cleanly fall back to re-encoding instead of corrupting outputs.
  - Scoped cache state files by `(output_dir_key, atlas_name)` (`state-v2-<scope>.json`) so independent projects sharing a `cache_dir` neither contaminate nor evict each other's incremental/layout caches.
  - Rejected path traversal separators (`/`/`\`/`..`) in channel names and accounted for preset effective spacing/gutters in `advise_decoded_assets` page-size recommendations.
  - Extended `AtlasDiff` to detect nine-slice and polygon-only metadata changes (`sprite_metadata_changed`).
- **Offline Packing & Determinism (`tex-packer-layout`)**:
  - Fixed the exclusive-page fast path (`WorkItem::exclusive_size`) to trigger only when *every* feasible orientation leaves insufficient space for a second item, eliminating rotation-induced false misses (verified against an exhaustive 41,616-pair finite-domain oracle: 0 missed across `Fast`, `Balanced`, and `Thorough`).
  - Reduced parallel layout candidate selection directly on Rayon without collecting every candidate layout into memory, and computed `SplitMix64::gen_range` modulo in `u64` for bit-identical `Search::Insane` determinism across 32-bit (`wasm32`) and 64-bit targets.
- **Mipmap Sampling, Reuse Validation & Compaction (`tex-packer-core`)**:
  - Preserved trailing partial 2×2 texel cells (`div_ceil(2)`) for `ClampEdge` sprite mipmaps so odd-sized opaque sprites do not sample background transparency at higher LODs.
  - Re-applied `alpha_bleed_rgba` on each straight-alpha `ColorSrgb` mip level so transparent bleed colors survive downsampling.
  - Validated rotation policy (including unswizzled normal maps) and sampling options (`mip_levels`, `alpha_bleed`, `premultiplied_alpha`) when rendering against a reused `Atlas`.
  - Guarded `RuntimeAtlas::compact()` against increasing live page count when the dynamic allocator requires more pages than the offline estimate.
- **GUI & Docs (`tex-packer-gui`, `README.md`)**:
  - Moved `advise_decoded_assets` off the UI thread into `worker.rs` so large asset folders never stall UI frames.
  - Fixed the `RuntimeAtlas` snippet in `README.md` and added a CI-compiled `crates/tex-packer-core/examples/runtime_atlas.rs` example.

### Added & Performance

- **`PreparedAtlas::bind(&atlas) -> Result<RenderPlan>` (`tex-packer-core`) & `PageHashIndex` (`tex-packer-pipeline`)**: Validates atlas compatibility and builds reverse region/sprite indices once per job instead of per `(page, channel)`, reducing multi-page small-atlas render time by 16%–40% and skipping page hash computation entirely when caching is disabled.

### Breaking

- **`tex-packer-layout`**: Dynamic allocators (`BucketedShelf`, `SplitTreeGuillotine`, `QuadtreeBuddy`) now issue 64-bit range-partitioned tickets (`TicketSource`) deferred until allocation fits; cloning inherits live snapshot tokens while diverging future allocations, and `AllocToken::to_raw()` returns `u128` (was `u64`).
- **`tex-packer-core`**: `runtime::Handle` now carries a private process-local `owner: u32` preventing cross-atlas resolve/evict misuse (external struct literal construction is no longer allowed), and slots whose `u32` generation exhausts are retired instead of wrapping.
- **`tex-packer-pipeline`**: `AtlasDiff` adds `pub sprite_metadata_changed: Vec<String>`, and page/layout cache keys bump to v2/v3 with integrity-checked `.blob` payloads.

## v0.4.0 - 2026-12-13

`v0.4.0` is a ground-up architectural rebirth separating pure `#![no_std]` geometric layout, GPU-aware pixel compositing and runtime atlasing, a declarative cached build pipeline, and thin CLI/GUI frontends. See [ADR-0001](docs/adr/0001-v0-4-rebirth-architecture.md) and the [v0.3 → v0.4 migration guide](docs/migrations/v0.4.md).

### Architecture & Workspace

- Split the workspace into five published crates with strict downward dependencies enforced by [`tools/check_boundaries.py`](tools/check_boundaries.py):
  `tex-packer-layout` → `tex-packer-core` → `tex-packer-pipeline` → `tex-packer-cli` & `tex-packer-gui`.
- Upgraded toolchain baseline to Rust `1.96` (Edition 2024) and updated core workspace dependencies (`egui`/`eframe 0.38`, `rfd 0.18`, `toml 1.2`, `blake3 1.8`, `notify 9.0`, `rayon 1.12`, `clap 4.6`, `ktx2 0.5`, opt-in `jagua-rs 2.0`).

### Added

- **`tex-packer-layout`** *(new crate)*:
  - Pure `#![no_std]` + `alloc` 2D geometry and packing kernel with **zero default runtime dependencies** and verified `wasm32-unknown-unknown` builds.
  - Hard `PageConstraint::limit` upper-bound invariant across `Free`, `PowerOfTwo`, `Square`, `PowerOfTwoSquare`, and `MultipleOf(step)` sizing.
  - Strictly monotonic deterministic offline search tiers (`Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`) combining `rectpack2D` reverse-stack empty spaces, Wei et al. Skyline-Fitness + repaired WasteMap, true maximal `MaxRects` + Global-Best, Filtered Beam Search (`FBS+COA`), ContactPoint, discrete non-monotonic-safe page-size search, and bounded fixed-seed parallel ILS sequence optimization.
  - Token-owned dynamic 2D allocators (`BucketedShelf`, `SplitTreeGuillotine`, `QuadtreeBuddy`) returning instance-scoped opaque `AllocToken` handles, fuzz-verified against pixel-bitmap overlap oracles and safe against stack overflow and `u32::MAX` wraparound.
- **`tex-packer-core`**:
  - Zero-copy borrowed `PixelView<'a>` across `R8`, `Rg8`, `Rgb8`, `Rgba8`, and `Bgra8`.
  - Synchronized multi-channel PBR packing (`albedo`, `normal`, `orm`, `emissive`, masks) under one shared geometric layout with normalized joint deduplication, tangent-normal rotation safety (optional 90° CW tangent swizzle), and `Rg8` +Z normal reconstruction.
  - GPU sampling pipeline: `ColorSrgb`-scoped alpha bleeding and premultiplied alpha, exact area-weighted per-sprite mipmap chains (up to 16 levels with per-page feasibility validation), `LinearData` uniform 4-channel mip filtering, and checked LCM GPU block alignment.
  - Pure-Rust conservative convex-hull tight polygon extraction with outward-only containment verification, plus strictly opt-in `polygon-jagua` irregular polygon nesting (`jagua-rs 2.0`, MPL-2.0).
  - Compact validated `Atlas` model, `u128`-safe `AtlasStats`, reversible native schema v3 JSON ([`schemas/tex-packer-atlas-document-v3.schema.json`](schemas/tex-packer-atlas-document-v3.schema.json)), and strongly typed PixiJS/Phaser-compatible TexturePacker JSON Hash/Array exporters ([hash](schemas/tex-packer-atlas-hash.schema.json), [array](schemas/tex-packer-atlas-array.schema.json)).
  - Independent `runtime::RuntimeAtlas` with generational `SpriteHandle`, `AtlasUpdate` GPU command stream (`CreatePage`, `Upload`, `CopyRegion`, `ClearPage`, `DestroyPage`), frame-fenced deferred reclamation, and atomic staged `compact()` with full rollback on `max_pages` overflow.
- **`tex-packer-pipeline`** *(new crate)*:
  - Strict `atlas.toml` manifests (`#[serde(deny_unknown_fields)]`), 6 engine-contract-honest presets (`AtlasPreset`: `quad-2d`, `sprite-2d`, `pixel-art`, `mip-2d`, `pbr-multi`, `fast-dev`), deterministic asset diagnostics (`advise_directory` / `advise_decoded_assets`), CLI override precedence, and relative path rebasing.
  - Deterministic sorted asset discovery with automatic pruning of nested `output.dir` and `build.cache_dir`, two-phase secondary channel suffix pairing, TGA extension-fallback decoding, and pre-decode / dry-run buffer-limit OOM guards.
  - BLAKE3 content-addressed layout and `.blob` page-artifact caching (`state-v2.json`), UV-stable incremental layout mode (strictly isolated from `Reproducible` builds), and `AtlasDiff`.
  - Parallel PNG, lossless WebP, and uncompressed **KTX2 v2.0** (full artifact-free per-sprite mip chains with accurate sRGB/UNORM Vulkan formats and premultiplied alpha DFD flags, ready for direct GPU upload or `toktx` block compression) encoding.
  - Transactional two-phase output publishing with backup rollback, input-overwrite collision rejection (`OutputOverwritesInput`), and output-dir + BLAKE3-verified stale file cleanup.
- **`tex-packer-cli`**:
  - Thin CLI over `tex-packer-pipeline` providing `advise`, `init`, `check`, `build`, `pack`, `watch`, `inspect`, `diff`, and `bench`.
  - Engine-contract `--preset` and `--auto` workflows, strict zero-write `--dry-run` and `check`, explicit boolean overrides (`--allow-rotation false` / `--no-rotation`), `--save-manifest` with automatic path rebasing, and dynamic multi-root `notify 9.0` debounced watching.
- **`tex-packer-gui`**:
  - Rebuilt on `egui` / `eframe 0.38` (`wgpu`) and `rfd 0.18` as an Atlas Inspector & Project Editor sharing `tex-packer-pipeline`.
  - Progressive-disclosure Quick Setup + live Asset Advisor card (zero extra disk decoding), collapsed Advanced GPU/Packing panels, `Arc`-shared decoded assets and `Arc<Atlas>` zero-clone rendering, 100 ms debounced monotonic cancellable background jobs, O(1) GPU tiled checkerboard, premultiplied-alpha preview correctness, virtualized sprite list, and non-destructive Content / Allocation / Tight Polygon / Dedup Alias overlays.

### Removed & Breaking

- Removed legacy YAML configs (`serde_yaml_ng`), 900-line `FlatConfigDto`, and 7 unverified Handlebars third-party templates (`unity`, `godot`, `phaser3*`, `spine`, `cocos`, `unreal`).
- Replaced v0.3 core workflow facades, `tinyvec`, and native schema v2 with v0.4 APIs and schema v3.

---

## v0.3.0 - 2026-07-19

Source-breaking architecture iteration tracked in [PR #2](https://github.com/Latias94/tex-packer/pull/2):

- Added pixel-exact offline deduplication preserving logical frame order and source reconstruction records (building on [PR #1](https://github.com/Latias94/tex-packer/pull/1) by [@phamtuan993](https://github.com/phamtuan993)).
- Introduced validated `OfflinePacker`, `AtlasSession`, `RuntimeAtlas`, opaque IDs, and schema v2 reversible persistence (superseded by `v0.4.0`).
- Separated logical frame, physical region, content, allocation, and page occupancy metrics across Core, CLI, and GUI.
- Hardened runtime append atomicity and indexed lookup performance.

## v0.2.0 - 2026-05-22

- Improved packing correctness for rotation, padding, extrusion, multi-page atlases, transparent images, and trimmed sprites.
- Stabilized CLI packing and GUI preview/export workflows with stronger regression tests and stricter CI lint gates.
