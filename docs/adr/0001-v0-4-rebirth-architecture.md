# ADR-0001: v0.4 Fearless Rebirth Architecture

- **Status**: Accepted
- **Date**: 2026-12-13
- **Supersedes**: v0.3 core architecture (removed in v0.4)

## Context & Decision Drivers

A dual-model full-codebase audit of v0.3.0 established that while separating physical `Region` from logical `Frame` and separating `content` from `allocation` were strong domain decisions, v0.3 accumulated structural debt and correctness gaps:

- `tex-packer-core` unconditionally pulled `image` with default codecs (plus a no-op `image` feature) and `serde_json::Value` exporters, blocking `no_std`/WASM pure-layout embedding.
- Configuration was duplicated across three core builders, a 900-line CLI `FlatConfigDto` (where YAML overwrote CLI flags), and an independent GUI draft.
- Algorithm bugs included a dead Skyline `WasteMap`, a non-maximal default `MaxRects`, `O(N^2)` multi-page rescans, non-monotonic `Quality < Fast` auto portfolios, `Instant::now()` WASM panics, and a P0 overlap bug in `RuntimeShelfPlacement` caused by coordinate re-lookup on deallocation.
- CLI and GUI maintained separate asset discovery, naming, packing, and export code paths, and unverified Handlebars engine templates emitted HTML-escaped JSON and mismatched rotation conventions.

The repository stays on `0.x` minor releases, allowing clean breaking architecture upgrades.

## Decision Outcome

### 1. Workspace Topology (5 Published Crates)

```text
tex-packer-cli       tex-packer-gui
       \                  /
        v                v
        tex-packer-pipeline
                 |
                 v
          tex-packer-core
                 |
                 v
         tex-packer-layout (no_std + alloc, 0 default deps)
```

- **`tex-packer-layout`**: Pure `no_std + alloc` geometric kernel with half-open `Rect`, non-zero `Extent`, hard `PageConstraint` limits, explicit `Orientation`, offline modern packing portfolio (`rectpack2D` reverse-stack empty spaces, Wei et al. Skyline-Fitness + repaired WasteMap, true maximal `MaxRects` + Global-Best, Filtered Beam Search + Corner-Occupying Actions, deterministic fixed-seed ILS/BRKGA, discrete non-monotonic-safe page-size search), and token-based dynamic 2D allocators (`BucketedShelf`, `SplitTreeGuillotine`, `QuadtreeBuddy`).
- **`tex-packer-core`**: Borrowed `PixelView<'a>` (`R8`, `Rg8`, `Rgb8`, `Rgba8`, `Bgra8`), multi-channel PBR `SpriteInput` (Albedo/Normal/ORM/Emissive packed under one shared layout with tangent-normal rotation protection), GPU sampling pipeline (Alpha Bleeding, Premultiplied Alpha, per-sprite Mipmap chains with safe gutters, 4x4/8x8 block alignment), compact flat `Atlas` + `SpriteView<'a>`, pure-Rust tight convex-hull polygon extraction with optional opt-in `polygon-jagua` (`jagua-rs 2.0`, MPL-2.0 isolated behind feature flag), native schema v3 persistence, standard TexturePacker JSON Hash/Array typed exporters, and an independent generational-handle GPU `runtime` module emitting `AtlasUpdate` command streams with frame-fenced deferred reclamation and compaction.
- **`tex-packer-pipeline`**: Unified project engine consuming declarative `atlas.toml` manifests (with CLI flag overrides), deterministic sorted relative-path discovery, BLAKE3 content-addressed build cache, explicit `reproducible` vs. `incremental` (UV-stable) modes, parallel PNG/WebP/KTX2 encoding, `AtlasDiff`, and transactional staging/publishing.
- **`tex-packer-cli` & `tex-packer-gui`**: Thin frontends delegating all build/export semantics to `tex-packer-pipeline`. CLI exposes `build`, `pack`, `check`, `watch`, `inspect`, `diff`, and `bench`. GUI runs `eframe 0.38` (`wgpu`) as an Atlas Inspector & Project Editor with monotonic job revisions, tiled GPU checkerboard preview, and Region/channel/mip/polygon diagnostics.

### 2. Verifiable Invariants

- `tex-packer-layout` compiles for `wasm32-unknown-unknown` with `--no-default-features` and zero external runtime dependencies.
- `PageConstraint::limit` is strictly enforced before and after page sizing.
- Offline search tiers form a deterministic nesting (`Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`) whose outputs are invariant to thread count.
- Dynamic allocators verify zero overlap via pixel-bitmap oracle fuzzing across Debug and Release builds.
- Unverified Handlebars engine templates (`unity`, `godot`, `phaser3`, `spine`, `cocos`, `unreal`) are removed; every retained output format (native v3 JSON, TexturePacker JSON, PNG, WebP, KTX2) is round-trip verified by a real parser in CI.

## Consequences & Trade-offs

- **Gains**: Clean zero-dependency embeddable layout crate; modern density and throughput; true PBR/GPU-sampling differentiation; eliminated CLI/GUI drift; strictly separated MIT/Apache-2.0 default tree vs. opt-in MPL-2.0 `jagua-rs`.
- **Costs**: Complete source break from v0.3 Rust APIs and CLI YAML/template flags; higher initial implementation scope managed across discrete verified waves.

## Considered Options

- **5 published crates (`layout` → `core` → `pipeline` → `cli`/`gui`) (Selected)**: Gives pure-layout consumers a zero-dep crate, unifies CLI/GUI over one shared publishable pipeline crate (required by crates.io for publishing `cli` and `gui`), and keeps `tex-packer-core` lightweight and wasm32-compatible.
- **6 separate published crates**: Rejected for v0.4 because splitting `runtime` and `build` into independently published crates adds release churn before their APIs settle.
- **Incremental hotfix on v0.3 without breaking changes**: Rejected because preserving `FlatConfigDto`, mandatory `image` deps, and coordinate-guessed runtime allocators would perpetuate the core architectural bottlenecks.
- **Keep Handlebars engine templates**: Rejected because maintaining engine-specific formats without real engine parsers caused silent escaping and rotation bugs.
