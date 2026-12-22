# tex-packer-pipeline

Shared offline texture atlas build pipeline powering `tex-packer-cli` and `tex-packer-gui` (MSRV Rust 1.98).

## Capabilities

- Strict `atlas.toml` manifest parsing (`#[serde(deny_unknown_fields)]`), 6 engine-contract-honest `AtlasPreset` profiles, deterministic `advise_directory` / `advise_decoded_assets` asset diagnostics, CLI override merging, and relative path rebasing
- Rich asset authoring: deterministic sorted discovery, automatic output/cache pruning, multi-channel PBR suffix pairing (`_n`, `_orm`, `_e`), ordered `[[sprite_rules]]` globs, `<stem>.meta.toml` sidecars, Android `.9.png` guide parsing & stripping, uniform `[sources.grid]` sprite-sheet slicing, and a pure-Rust zero-unsafe Aseprite (`.ase`/`.aseprite`) binary reader
- Parallel image decoding (8-bit, 16-bit PNG, OpenEXR/HDR, TGA extension fallback, pre-decode memory guards) into `Arc`-shared `PixelBuffer`s
- BLAKE3 content-addressed layout and per-channel `.blob` page caching plus UV-stable incremental packing
- Parallel PNG (8-bit & 16-bit), lossless WebP, and **KTX2 v2.0** encoding — including single-file `Texture2DArray` and pure-Rust deterministic **BC4 / BC5 / BC6H / BC7** block compression (plus optional external `toktx` UASTC/ASTC 4×4 bridge)
- Zero-dependency typed Rust binding generation (`SpriteId` + `AnimationId`), lossless atlas unpacking (`unpack_atlas` for JSON/`TPAT` + PNG/WebP/KTX2 2D & Array), semantic diffing (`AtlasDiff`), and transactional output publishing with overwrite protection and hash-verified stale artifact cleanup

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
