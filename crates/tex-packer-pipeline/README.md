# tex-packer-pipeline

[![crates.io](https://img.shields.io/crates/v/tex-packer-pipeline.svg)](https://crates.io/crates/tex-packer-pipeline)
[![docs.rs](https://docs.rs/tex-packer-pipeline/badge.svg)](https://docs.rs/tex-packer-pipeline)

Shared offline texture atlas build pipeline powering [`tex-packer-cli`](https://crates.io/crates/tex-packer-cli) and [`tex-packer-gui`](https://crates.io/crates/tex-packer-gui) (MSRV Rust `1.98`, `#![forbid(unsafe_code)]`).

## Capabilities

- **Declarative manifests & presets**: Strict `atlas.toml` parsing (`#[serde(deny_unknown_fields)]`), 6 engine-contract `AtlasPreset` profiles, deterministic `advise_directory` / `advise_decoded_assets` asset diagnostics, CLI override merging, and relative path rebasing.
- **Exhaustive authoring discovery**: Deterministic sorted discovery with conservation-checked secondary PBR suffix pairing (`_n`, `_orm`, `_e`), single-source cross-platform path normalization (`canonicalize_clean`, `normalize_path_key`, `path_is_within`, `nearest_existing_ancestor`), ordered `[[sprite_rules]]` globs, `<stem>.meta.toml` sidecars, Android `.9.png` guide parsing & stripping, uniform `[sources.grid]` sprite-sheet slicing, and a pure-Rust zero-unsafe Aseprite (`.ase`/`.aseprite`) binary reader.
- **Parallel decode & BLAKE3 cache**: 8-bit, 16-bit PNG, OpenEXR/HDR, and TGA decoding into `Arc`-shared `PixelBuffer`s with pre-decode OOM guards, content-addressed `.blob` page caching, and UV-stable incremental builds.
- **GPU-ready encoding**: Parallel PNG (8/16-bit), lossless WebP, and **KTX2 v2.0** encoding — including single-file `Texture2DArray` and pure-Rust deterministic **BC4 / BC5 / BC6H / BC7** block compression (plus bounded, cancellable external `toktx` UASTC / ASTC 4×4 bridge).
- **Bindings, unpack, diff & atomic publish**: Zero-dependency typed Rust binding codegen (`SpriteId` + `AnimationId`), lossless `unpack_atlas` (JSON/`TPAT` + PNG/WebP/KTX2 2D & Array → PNG/EXR), semantic `AtlasDiff`, and cross-process locked (`BuildLock`), WAL-recoverable transactional publishing (`ProjectManifest::save_atomic`, input-overwrite protection, and hash-verified stale cleanup).

## Example

```rust
use std::path::Path;
use tex_packer_pipeline::{BuildRequest, ProjectManifest, execute_build};

let manifest = ProjectManifest::from_file(Path::new("atlas.toml"))?;
let report = execute_build(BuildRequest {
    manifest: &manifest,
    base_dir: Path::new("."),
    dry_run: false,
    cancel: None,
    preloaded_assets: None,
    retain_rendered_pages: false,
})?;
println!("Built {} page(s) in {} ms", report.atlas.pages().len(), report.elapsed_ms);
```
