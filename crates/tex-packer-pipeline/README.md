# tex-packer-pipeline

Shared offline texture atlas build pipeline powering `tex-packer-cli` and `tex-packer-gui`.

## Capabilities

- Strict `atlas.toml` manifest parsing (`#[serde(deny_unknown_fields)]`), 6 engine-contract-honest `AtlasPreset` profiles, deterministic `advise_directory` / `advise_decoded_assets` asset diagnostics, CLI override merging, and relative path rebasing
- Deterministic sorted asset discovery with automatic pruning of nested output/cache directories and multi-channel PBR suffix pairing (`_n`, `_orm`, etc.)
- Parallel image decoding (with TGA extension fallback and pre-decode buffer-limit checks) into `Arc`-shared `PixelBuffer`s
- BLAKE3 content-addressed layout and `.blob` page caching plus UV-stable incremental packing
- Parallel PNG, lossless WebP, and uncompressed **KTX2 v2.0** (full artifact-free per-sprite mip chains for direct GPU upload or `toktx` block compression) encoding
- Semantic atlas diffing (`AtlasDiff`) and transactional output publishing with input-overwrite rejection and hash-verified stale artifact cleanup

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
