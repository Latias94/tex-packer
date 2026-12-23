# Changelog

All notable changes to `tex-packer` are documented in this file. The project stays on `0.x` minor releases and prefers clean, well-documented breaking improvements over legacy shims.

## v0.7.0 - 2026-12-23

`v0.7.0` consolidates core architectural abstractions and closes concurrency, path-safety, runtime-atlas, and multi-channel correctness gaps across all five workspace crates with zero new third-party dependencies.

### Added

- **Seeded `MaxRects` & Zero-Clone Candidate Scoring (`tex-packer-layout`)**:
  - Exposed `#![no_std]` `MaxRectsFreeSpace::{new, insert}` for incremental page packing from pre-placed obstacles, replacing `tex-packer-core`'s hand-rolled `O(N²)` free-rectangle pruning.
  - Switched offline search candidate scoring (`Balanced` / `Thorough` / `Insane`) to borrow raw placements and materialize only the winning layout, preserving bit-identical determinism and tier monotonicity.
- **`AtlasIndex<'a>`, `Atlas::sprite_at`, Unified Mip Math & `RuntimeAtlas` Upgrades (`tex-packer-core`)**:
  - Added O(1) `Atlas::sprite_at(usize)` (pairing directly with generated `SpriteId::index()`) and borrowed `AtlasIndex<'a>` (`Atlas::build_index()`) with O(1) `sprite`, `sprite_indices`, `animation`, `texture_binding`, and `page_sprite_indices` lookups.
  - Consolidated all 8-bit and 16-bit/HDR BFS dilation paths into a single generic `DilationKernel`, and exported canonical `sampling::{mip_extent_size, mip_rect_bounds, premultiply_rgba_f32}` helpers shared by core rendering and GUI overlays.
  - Split `runtime` into five cohesive submodules (`mod`, `slots`, `pages`, `fences`, `commands`) while preserving public paths; added entry pinning (`RuntimeAtlas::{pin, unpin, is_pinned}`), `BTreeSet`-backed `O(k log N)` LRU eviction, optional runtime upload preprocessing (`RuntimeAtlasOptions::{alpha_bleed, bleed_threshold, premultiplied_alpha, mask_secondary_channels}` + `with_*` builders), and `RuntimeStats::retired_pages`.
- **Single-Source Paths, Cross-Process `BuildLock`, WAL Recovery & Atomic Manifests (`tex-packer-pipeline`)**:
  - Added [`paths`](crates/tex-packer-pipeline/src/paths.rs) as the workspace's sole `fs::canonicalize` owner, exporting `canonicalize_clean` and `nearest_existing_ancestor` alongside `normalize_path_key` and `path_is_within` (resolving existing symlinked ancestors left-to-right, collapsing `.`/`..` across nonexistent tails, and stripping Windows `\\?\` verbatim prefixes).
  - Added stdlib `File::try_lock()` cross-process `BuildLock` (sorted `PathKey` lock acquisition order to prevent deadlocks), write-ahead transaction journal (`.tex-packer-tx.json`) + `recover_and_sweep_staging` for mid-batch crash recovery and orphan `.tmp`/`.bak` cleanup, and `ProjectManifest::save_atomic`.
  - Added bounded-concurrency, timed-out, cooperatively cancellable external subprocess execution for `toktx` with bounded pipe draining and guaranteed process termination.
  - Added `AtlasDiff::sprite_order_changed` to detect sprite table reorderings alongside key/region/metadata diffs.

### Fixed & Hardened

- **Overwrite Protection & Concurrent Builds (`tex-packer-pipeline`, `tex-packer-cli`)**:
  - Fixed a P0 input-overwrite bypass when nonexistent intermediate directories with `..` (e.g., `new/../sprites`) stalled ancestor resolution, and added a post-`create_dir_all` re-check plus fresh incremental cache reload and output plan recomputation under `BuildLock`.
  - Wired `cli init`, `cli advise --write`, and GUI `save_manifest` through `ProjectManifest::save_atomic`, and propagated rollback failures explicitly in `write_atomic` and `publish_files_transactionally`.
  - Hardened `tex-packer watch` to install watchers before the initial build, watch `nearest_existing_ancestor` for not-yet-created roots, re-sync watched roots on valid manifest edits even after failed builds, and filter self-written/staging events when `source_dir == out_dir`.
- **Runtime Atlas & Multi-Channel Correctness (`tex-packer-core`)**:
  - Cleared stale margin/gap pixels (`allocation \ dirty_rect`) on both CPU mirrors and `AtlasUpdate::Clear` (emitted before `Upload`) whenever reusing an existing page allocation, preventing bilinear glyph ghosts when `clear_on_evict == false`.
  - Fixed `RuntimeAtlas::compact()` on grown pages to include grown dimensions and return `Ok(0)` without mutating state when compaction cannot fit within `max_pages`.
  - Included exact raw primary alpha values in multi-channel deduplication fingerprints and equality checks so high-precision inputs (`Rgba16F` → `Rgba8`) with tiny alpha differences never alias different secondary PBR mips, and computed 16-bit/HDR premultiplied backgrounds in `f32`.
- **Pipeline Decoding, HDR Compression, Unpack & Codegen (`tex-packer-pipeline`, `tex-packer-gui`)**:
  - Unified `R8`/`R16` luminance extraction across RGB and RGBA/Aseprite sources, added expansion count/byte budgets and inner cancellation checks to Aseprite and grid-sheet slicing, and resolved `page_group` hash collisions deterministically.
  - Detected negative or non-finite RGB channels before unsigned `BC6H` encoding (`Auto` falls back cleanly to lossless `Rgba16F`; explicit `Bc6h` errors clearly) and validated uncompressed KTX2 `Texture2DArray` mip-0 byte budgets upfront.
  - Hardened `unpack_atlas` to protect all declared bindings and sibling channel/mip filenames under CLI overrides, reject `Rgb8` substitution for alpha-bearing bindings, and verify KTX2 DFD premultiplied-alpha flags.
  - Deduplicated `SpriteId::from_key` match arms and emitted `rustc -D warnings`-clean identifiers under `DuplicateKeys::Preserve`.
  - Wired GUI `viewport.rs` overlays and hit-testing to `sampling::{mip_extent_size, mip_rect_bounds}`, preserved `Reload Sources` intent across active exports (`pending_force_reload`), enabled BLAKE3 blob cache reuse on GUI exports, and bounded GPU preview texture cache size.

### Breaking & Upgrade Guide (`v0.6 → v0.7`)

- **`tex-packer-core`**:
  - `RuntimeAtlasOptions` adds `alpha_bleed`, `bleed_threshold`, `premultiplied_alpha`, and `mask_secondary_channels` (defaulting to disabled/safe values; use `..Default::default()` or the `with_*` builder methods).
  - `RuntimeStats` adds `pub retired_pages: usize`.
- **`tex-packer-pipeline`**:
  - `AtlasDiff` adds `pub sprite_order_changed: bool`.

---

## v0.6.0 - 2026-12-22

`v0.6.0` turns `tex-packer` into a complete, production-ready game-engine texture atlas toolchain: engine-grade PBR edge/mip fidelity, 16-bit and HDR half-float pipelines, Aseprite/grid/`.9.png`/rules authoring, single-file **KTX2 v2.0 `Texture2DArray`** with pure-Rust **BC4 / BC5 / BC6H / BC7** block compression, zero-dependency **`TPAT` v1** binary metadata, typed Rust binding codegen, lossless atlas unpacking, and full LRU + multi-channel + zero-invalidation in-place growth in `RuntimeAtlas`.

### Added

- **Co-page Affinity & In-Place Dynamic Growth (`tex-packer-layout`)**:
  - Added `LayoutItem::with_page_group(u32)` so flipbook animation sets remain guaranteed on a single atlas page (failing loudly with `LayoutError::GroupTooLarge` when a single group exceeds page capacity).
  - Added zero-invalidation in-place `grow(new_size)` across `BucketedShelfAllocator`, `SplitTreeGuillotineAllocator`, and `QuadtreeBuddyAllocator`, preserving every live `AllocToken` and top-left `Rect` coordinate for lazy GPU glyph atlases (`512² → 1024² → 2048²`).
- **16-bit/HDR PBR, Geometry Helpers, Texture Bindings, `TPAT` v1 & `RuntimeAtlas` (`tex-packer-core`)**:
  - Added `PixelFormat::{R16, Rgba16, Rgba16F}` with pure-Rust IEEE-754 binary16 `f16_to_f32` / `f32_to_f16` (round-to-nearest-even including subnormal boundaries), `ChannelSpec::height_r16`, `ChannelSpec::emissive_hdr`, unified `PixelFormat` codec helpers, and full 16-bit/HDR linear-light alpha bleeding, masked dilation, premultiply, mipmap generation (preserving `> 1.0` HDR energy), and zero-alloc streaming deduplication.
  - Added secondary PBR silhouette masking (`SamplingOptions::mask_secondary_channels`, default `true`): dilates Normal / ORM / Emissive outside the primary albedo silhouette (with unit-normal renormalization) and weights secondary mipmaps by full-precision primary alpha to eliminate HD-2D edge halos and flattened normals.
  - Added explicit tangent-space normal rotation conventions `NormalRotation::{Disallow, SwizzleDirectX, SwizzleOpenGl, Preserve}` and bidirectional `NormalSwizzleDirection::{Forward90Cw, Inverse90Cw}` with exact `128`-centered (8-bit) and `32768`-centered (16-bit) reflection symmetry so flat normals stay invariant under 90° CW rotation.
  - Upgraded `alpha_bleed_rgba` to linear-light averaging with configurable `bleed_threshold` (defaulting to `TrimMode::Alpha::threshold`) and reusable `BleedScratch`.
  - Added `SpriteView` engine geometry helpers: `uv_quad(UvOrigin)`, `trimmed_pivot()`, `trimmed_nine_slice()`, and `polygon_mesh(UvOrigin, pivot)` with `PolygonOptions::inflate_px` and clipped edge-reduction fallback.
  - Added first-class `AnimationClip`, `AnimationFrame`, `AnimationDirection`, `Atlas::{animations, animation, set_animations, animation_page_index}`, published texture bindings (`ChannelTextureBinding`, `TextureContainer`, `GpuTextureFormat`, `Atlas::{textures, texture_binding, set_textures, clear_textures}` with exact block-compressed `Atlas::stats().estimated_gpu_bytes`), and Native Schema v4 ([`schemas/tex-packer-atlas-document-v4.schema.json`](schemas/tex-packer-atlas-document-v4.schema.json)).
  - Added zero-dependency compact binary **`TPAT` v1** persistence (`Atlas::to_bytes` / `Atlas::from_bytes`, available under `--no-default-features` and `wasm32-unknown-unknown`) with strict bounds and a symmetric 256 MiB cumulative decode allocation ceiling.
  - Upgraded `RuntimeAtlas` with lazy in-place page growth (`RuntimeAtlasOptions::glyph_atlas`, `grow_page`, `AtlasUpdate::ResizePage`), frame-clock LRU eviction (`begin_frame`, `touch`, `evict_lru`, `evict_lru_immediate`, `evict_lru_for_area`), synchronized multi-channel PBR pages (`RuntimeAtlasOptions::multi_channel`, `insert_channels`, `update_channel`, `update_channels`, `page_channel_pixels`), `WGPU_COPY_BYTES_PER_ROW_ALIGNMENT` + `align_upload_rows`, and a runnable FIFO staging-buffer example ([`examples/wgpu_runtime_atlas.rs`](crates/tex-packer-core/examples/wgpu_runtime_atlas.rs)).
- **Authoring Pipeline, KTX2 `Texture2DArray` + Pure-Rust BCn, Codegen & Unpack (`tex-packer-pipeline`)**:
  - Added pure-Rust zero-unsafe Aseprite (`.ase`/`.aseprite`) binary reader (`parse_aseprite`) supporting 32/16/8bpp, header flags & speed, Background-layer transparent index rules, nested layer visibility, `Arc`-shared linked cels with per-frame palette snapshots, tags (`AnimationDirection` + repeat), and multi-keyframe slices (canvas-space 9-slice & pivot).
  - Added `[[sprite_rules]]` declaration-order glob rules, `<stem>.meta.toml` sidecars, Android `.9.png` auto-detection & border stripping (with normalized secondary channel pairing), uniform `[sources.grid]` sprite-sheet slicing with optional `animation_fps`, and `PageGroupMode::{Auto, None, Source, ParentDir, TopDir}` + `group_animations`.
  - Added single-file **KTX2 v2.0 `Texture2DArray`** output (`[output] texture_array = true`) and pure-Rust deterministic **BC4 / BC5 (`PeakBounded` for normals) / BC6H (`Rgba16F` HDR) / BC7** block compression via `texture-compressor 0.2.4`, plus an optional external `toktx` bridge for UASTC / ASTC 4×4.
  - Added zero-dependency typed Rust binding generator (`generate_rust_bindings`, `write_rust_bindings_file`, `MetadataFormat::Rust`) emitting compile-time `SpriteId` and `AnimationId` enums.
  - Added lossless atlas unpacker (`unpack_atlas`, `load_atlas_file`) supporting Native v4 JSON & `TPAT` `.atlas.bin`, PNG/WebP/uncompressed KTX2 (2D & `Texture2DArray`), 16-bit PNG & 32F OpenEXR output, 90° un-rotation + format-exact inverse normal un-swizzle, linear-light un-premultiply, and transactional overwrite-safe publishing.
  - Exported cross-platform path normalization helpers (`normalize_path_key`, `path_is_within`) handling Windows `\\?\` verbatim prefixes, case-insensitivity, nonexistent/deleted leaves, and sibling-prefix boundaries.
- **CLI & Desktop Inspector (`tex-packer-cli`, `tex-packer-gui`)**:
  - Added `tex-packer codegen` and `tex-packer unpack` subcommands, `--texture-array`, `--compression`, `--compression-effort`, `--page-group-mode`, `--metadata binary|rust`, and `.atlas.bin` support in `inspect` and `diff`.
  - Added GUI controls for Co-page Groups, Bleed Threshold (with Auto reset), Normal Rotation, KTX2 `Texture2DArray`, GPU Compression & BCn Effort, Binary/Rust metadata, Co-page Group / Pivot / Nine-Slice viewport overlays (respecting selected dedup alias), and an Animations inspector section.
- **Documentation & Verification**:
  - Completed full public rustdoc coverage across `tex-packer-layout`, `tex-packer-core`, and `tex-packer-pipeline` (zero `missing_docs` and `RUSTDOCFLAGS="-D warnings"` clean), added runnable doctests across all three library crates, and added `[package.metadata.docs.rs]` (`all-features = true`) and `.config/nextest.toml`.

### Fixed & Hardened

- **Exhaustive Source Partition & Overwrite Safety**: Extracted `SourceFilePartition` in `discover.rs` with runtime conservation verification so every matched file is either owned as a primary sprite, uniquely attached as a secondary channel, or explicitly rejected as `ChannelMismatch` / `DuplicateSpriteKey` — eliminating silent drops of normalized-stem collisions (`a_0.9.png` + `a_0.png`) or chained suffixes (`a_n_n.png`).
- **Windows `watch` & `advise` Path Drift**: Replaced raw `std::fs::canonicalize` + `starts_with` checks in `tex-packer watch` and `detect_pbr_channels` with `path_is_within` / `normalize_path_key`, preventing deleted output files inside `out_dir` from losing `\\?\` prefixes and triggering rebuild loops on Windows.
- **KTX2, Unpack & HDR Consistency**: Unified KTX2 `VkFormat` / DFD / `GpuTextureFormat` metadata mapping, enforced exact channel×compression compatibility and uniform per-channel HDR compression across multi-page non-array builds, hardened `unpack_atlas` container magic/DFD/OOM checks, and preserved native source alpha for deduplication & secondary PBR masking even when targeting alpha-less primary formats (`Rgb8`).
- **GUI Worker Lifecycle**: Replaced detached background threads and error-prose string matching with a single owned panic-isolated worker thread (`JobStatus::{Completed, Cancelled, Failed}`), ensuring active `Export` jobs cannot be preempted by auto-`Preview` and thread creation errors surface cleanly instead of panicking.

### Breaking & Upgrade Guide (`v0.5 → v0.6`)

- **MSRV**: `tex-packer-layout` and `tex-packer-core` stay on Rust **`1.96`**; `tex-packer-pipeline`, `tex-packer-cli`, and `tex-packer-gui` bump to Rust **`1.98`** (required by `texture-compressor 0.2.4`).
- **Native Document Schema v3 → v4**: Adds `bleed_threshold`, `mask_secondary_channels`, `ChannelSemantic::TangentNormal { rotation }`, 16-bit/HDR pixel formats, optional `animations`, and optional published `textures` bindings (`ChannelTextureBinding` + `GpuTextureFormat`); v3 JSON documents are cleanly rejected.
- **`tex-packer-core`**:
  - `ChannelSemantic::TangentNormal { swizzle_on_rotate: bool }` → `ChannelSemantic::TangentNormal { rotation: NormalRotation }`:
    - `swizzle_on_rotate: false` → `ChannelSpec::normal(NormalRotation::Disallow)`
    - `swizzle_on_rotate: true` → `ChannelSpec::normal(NormalRotation::SwizzleDirectX)` *(or `NormalRotation::SwizzleOpenGl` for OpenGL `+Y` up)*
  - `AtlasUpdate::{CreatePage, ResizePage}` now include `channel_count: usize`, `AtlasUpdate::{Upload, Clear}` now include `channel_index: usize`, and `AtlasUpdate::ResizePage` is a new variant to handle in your GPU command bridge (copying the top-left `old_size` region into the new `new_size` texture).
- **`tex-packer-pipeline`**:
  - `PageGroupMode::Auto` is now the default (keeps multi-frame Aseprite/grid animations on one page while leaving standalone images ungrouped; pass `PageGroupMode::None` to disable automatic grouping).
  - `DecodedAssetSet` adds `input_files` and `animations`; `DecodedSprite` adds `channel_hashes`, `page_group`, `pivot`, `nine_slice`, `allow_rotation`; `AtlasDiff` adds `animations_changed` and `textures_changed`.
  - Upgraded `walkdir` `2 → 3`.

---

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

- **`tex-packer-layout`**: Dynamic allocators (`BucketedShelfAllocator`, `SplitTreeGuillotineAllocator`, `QuadtreeBuddyAllocator`) now issue 64-bit range-partitioned tickets deferred until allocation fits; cloning inherits live snapshot tokens while diverging future allocations, and `AllocToken::to_raw()` returns `u128` (was `u64`).
- **`tex-packer-core`**: `runtime::Handle` now carries a private process-local owner preventing cross-atlas resolve/evict misuse (external struct literal construction is no longer allowed), and slots whose `u32` generation exhausts are retired instead of wrapping.
- **`tex-packer-pipeline`**: `AtlasDiff` adds `pub sprite_metadata_changed: Vec<String>`, and page/layout cache keys bump to v2/v3 with integrity-checked `.blob` payloads.

---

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
  - Token-owned dynamic 2D allocators (`BucketedShelfAllocator`, `SplitTreeGuillotineAllocator`, `QuadtreeBuddyAllocator`) returning instance-scoped opaque `AllocToken` handles, fuzz-verified against pixel-bitmap overlap oracles and safe against stack overflow and `u32::MAX` wraparound.
- **`tex-packer-core`**:
  - Zero-copy borrowed `PixelView<'a>` across `R8`, `Rg8`, `Rgb8`, `Rgba8`, and `Bgra8`.
  - Synchronized multi-channel PBR packing (`albedo`, `normal`, `orm`, `emissive`, masks) under one shared geometric layout with normalized joint deduplication, tangent-normal rotation safety, and `Rg8` +Z normal reconstruction.
  - GPU sampling pipeline: `ColorSrgb`-scoped alpha bleeding and premultiplied alpha, exact area-weighted per-sprite mipmap chains (up to 16 levels with per-page feasibility validation), `LinearData` uniform 4-channel mip filtering, and checked LCM GPU block alignment.
  - Pure-Rust conservative convex-hull tight polygon extraction with outward-only containment verification, plus strictly opt-in `polygon-jagua` irregular polygon nesting (`jagua-rs 2.0`, MPL-2.0).
  - Compact validated `Atlas` model, `u128`-safe `AtlasStats`, reversible native JSON persistence, and strongly typed PixiJS/Phaser-compatible TexturePacker JSON Hash/Array exporters ([hash](schemas/tex-packer-atlas-hash.schema.json), [array](schemas/tex-packer-atlas-array.schema.json)).
  - Independent `runtime::RuntimeAtlas` with generational `Handle`, `AtlasUpdate` GPU command stream, frame-fenced deferred reclamation, and atomic staged `compact()` with full rollback on `max_pages` overflow.
- **`tex-packer-pipeline`** *(new crate)*:
  - Strict `atlas.toml` manifests (`#[serde(deny_unknown_fields)]`), 6 engine-contract-honest presets (`AtlasPreset`: `quad-2d`, `sprite-2d`, `pixel-art`, `mip-2d`, `pbr-multi`, `fast-dev`), deterministic asset diagnostics (`advise_directory` / `advise_decoded_assets`), CLI override precedence, and relative path rebasing.
  - Deterministic sorted asset discovery with automatic pruning of nested `output.dir` and `build.cache_dir`, two-phase secondary channel suffix pairing, TGA extension-fallback decoding, and pre-decode / dry-run buffer-limit OOM guards.
  - BLAKE3 content-addressed layout and `.blob` page-artifact caching, UV-stable incremental layout mode (strictly isolated from `Reproducible` builds), and `AtlasDiff`.
  - Parallel PNG, lossless WebP, and uncompressed **KTX2 v2.0** encoding.
  - Transactional two-phase output publishing with backup rollback, input-overwrite collision rejection (`OutputOverwritesInput`), and output-dir + BLAKE3-verified stale file cleanup.
- **`tex-packer-cli`**:
  - Thin CLI over `tex-packer-pipeline` providing `advise`, `init`, `check`, `build`, `pack`, `watch`, `inspect`, `diff`, and `bench`.
- **`tex-packer-gui`**:
  - Rebuilt on `egui` / `eframe 0.38` (`wgpu`) and `rfd 0.18` as an Atlas Inspector & Project Editor sharing `tex-packer-pipeline`.

### Removed & Breaking

- Removed legacy YAML configs (`serde_yaml_ng`), 900-line `FlatConfigDto`, and 7 unverified Handlebars third-party templates (`unity`, `godot`, `phaser3*`, `spine`, `cocos`, `unreal`).
- Replaced v0.3 core workflow facades, `tinyvec`, and native schema v2 with v0.4 APIs.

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
