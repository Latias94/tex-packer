# tex-packer-cli

Command-line GPU-aware texture atlas compiler, inspector, differ, binding generator, unpacker, and benchmark tool powered by `tex-packer-pipeline` (MSRV Rust 1.98).

## Installation

```bash
cargo install tex-packer-cli
```

## Commands

| Command | Description |
| --- | --- |
| `tex-packer advise <dir> [--write atlas.toml]` | Inspect sprites and recommend an explainable preset, page cap, PBR channels, and engine-contract notes |
| `tex-packer init [atlas.toml] [--preset ... \| --auto]` | Generate a starter or asset-tailored declarative project manifest |
| `tex-packer check [atlas.toml]` | Validate manifest, inputs, and layout with **zero disk writes** |
| `tex-packer build [atlas.toml]` | Compile textures (PNG / WebP / KTX2 v2.0 `Texture2DArray` + pure-Rust BC4/BC5/BC6H/BC7) + metadata (`native`, `binary`, `rust`, `tp-hash`, `tp-array`) with BLAKE3 caching |
| `tex-packer pack <dir> -o <out> [--auto \| --preset ...]` | Ad-hoc pack a folder with full override flags (`--texture ktx2 --fixed-size --texture-array --compression auto --metadata native,binary,rust`) |
| `tex-packer watch [atlas.toml]` | Debounced incremental rebuilds on asset or manifest edits |
| `tex-packer inspect <atlas.json \| atlas.atlas.bin>` | Report pages, fill efficiency, channels, animations, deduplication savings, and GPU memory |
| `tex-packer diff <old> <new>` | Diff two Native v4 JSON or `TPAT` `.atlas.bin` atlases (`--fail-on-change` exits with code `2` for CI gates) |
| `tex-packer codegen <atlas> [-o ids.rs]` | Emit self-contained typed Rust `SpriteId` + `AnimationId` bindings with overwrite protection |
| `tex-packer unpack <atlas> [-o dir]` | Restore individual PNG/EXR sprites (un-rotated, inverse normal un-swizzled, un-premultiplied) from JSON/`TPAT` + PNG/WebP/KTX2 |
| `tex-packer bench <dir>` | Benchmark `Fast`, `Balanced`, `Thorough`, and optional `Insane` tiers with decode isolated from layout timing |
