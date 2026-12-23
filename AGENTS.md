# AGENTS.md

Repository operating contract for `tex-packer` (`0.7.x` architecture).

## Verification Commands

Run these before committing any change:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo nextest run --workspace --all-features
cargo check -p tex-packer-layout --no-default-features --target wasm32-unknown-unknown
cargo check -p tex-packer-core --no-default-features --target wasm32-unknown-unknown
python3 tools/check_boundaries.py
```

## Workspace Architecture & Boundaries

See [ADR-0001](docs/adr/0001-v0-4-rebirth-architecture.md) for full rationale.

- **`tex-packer-layout`** (`crates/tex-packer-layout`): Pure `no_std + alloc` 2D geometry, offline packing algorithms, and dynamic 2D allocators. Default build carries **zero** third-party runtime dependencies and zero filesystem/clock access.
- **`tex-packer-core`** (`crates/tex-packer-core`): Borrowed `PixelView`, multi-channel PBR sets, GPU sampling (alpha bleeding, mipmap gutters, block alignment), tight polygon contour extraction (optional `polygon-jagua` feature), compact `Atlas` model, native v3 persistence, and GPU command-stream `runtime` atlas. Keep `image`, `serde`, `parallel`, and `polygon-jagua` strictly feature-gated.
- **`tex-packer-pipeline`** (`crates/tex-packer-pipeline`): Shared build pipeline for `atlas.toml` manifests, deterministic asset discovery, BLAKE3 cache, incremental UV-stable mode, PNG/WebP/KTX2 encoding, diffing, and atomic publishing. Both CLI and GUI delegate all I/O and packing workflows here.
- **`tex-packer-cli`** (`crates/tex-packer-cli`): Thin CLI interface (`build`, `pack`, `check`, `watch`, `inspect`, `diff`, `bench`) over `tex-packer-pipeline`. CLI flags always override `atlas.toml` values; `--dry-run` / `check` perform zero filesystem writes.
- **`tex-packer-gui`** (`crates/tex-packer-gui`): `egui`/`eframe` (`wgpu`) Atlas Inspector & Project Editor over `tex-packer-pipeline`. Background jobs use monotonic revisions, cancellation, and explicit `request_repaint()`.

## Non-Negotiable Invariants

- **Hard page limits**: `PageConstraint::limit` is an inviolable upper bound; `PowerOfTwo`, `Square`, and `MultipleOf` sizing must fit within `limit` rather than expanding past it.
- **Deterministic offline search**: `Search::Fast ⊂ Balanced ⊂ Thorough ⊂ Insane` must produce bit-identical layouts across runs and thread counts; higher tiers must never score worse than lower tiers on the same objective.
- **Token-owned dynamic allocations**: Every dynamic 2D allocator returns an opaque `AllocToken` consumed on deallocation; never infer allocator ownership by re-searching coordinates.
- **Physical vs. logical truth**: Keep `Region` (physical placement, `content` vs. `allocation`, `Orientation`) separate from `SpriteInfo` (logical key, source crop, channel/polygon metadata); derive `trimmed()` from `crop != full_source`.
- **Single-pass safe compositing**: Validate all bounds once before blitting; keep debug visualization strictly in GUI overlays rather than mutating output pixels.
- **Version policy**: Stay on `0.x` minor releases; prefer clean breaking improvements over legacy shims or unverified third-party template formats.
