# tex-packer-cli

Command-line GPU-aware texture atlas compiler, inspector, differ, and benchmark tool powered by `tex-packer-pipeline`.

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
| `tex-packer build [atlas.toml]` | Compile textures (PNG / WebP / uncompressed KTX2 v2.0 mip chains) + metadata with BLAKE3 caching |
| `tex-packer pack <dir> -o <out> [--auto \| --preset ...]` | Ad-hoc pack a folder with full override flags (`--no-rotation`, `--trim false`, `--texture ktx2`, `--save-manifest`) |
| `tex-packer watch [atlas.toml]` | Debounced incremental rebuilds on asset or manifest edits |
| `tex-packer inspect <atlas.json>` | Report pages, fill efficiency, channels, deduplication savings, and GPU memory |
| `tex-packer diff <old.json> <new.json>` | Diff two native v4 atlases (`--fail-on-change` exits with code `2` for CI gates) |
| `tex-packer bench <dir>` | Benchmark `Fast`, `Balanced`, `Thorough`, and optional `Insane` tiers with decode isolated from layout timing |
