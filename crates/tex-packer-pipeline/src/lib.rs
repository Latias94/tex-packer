//! Build, compare, and unpack texture atlases with the pipeline shared by the CLI and GUI.
//!
//! Start with a strict `atlas.toml` [`ProjectManifest`] or choose one of six [`AtlasPreset`]
//! profiles to match your renderer. For example, a quad renderer that only knows
//! page rectangles needs upright sprites with their original canvas sizes.
//!
//! ```
//! use tex_packer_pipeline::AtlasPreset;
//!
//! let project = AtlasPreset::Quad2d.build_manifest("sprites".into(), "out".into());
//! project.validate()?;
//! assert!(!project.atlas.allow_rotation);
//! assert!(!project.atlas.trim);
//! assert!(project.sampling.alpha_bleed);
//! # Ok::<(), tex_packer_pipeline::PipelineError>(())
//! ```
//!
//! # From source files to textures
//!
//! 1. Use [`advise_directory`] or [`advise_decoded_assets`] for deterministic
//!    diagnostics on channel pairing, transparency, duplicates, and page size.
//!    Check the suggested preset against the renderer's UV and blending support.
//! 2. [`discover_sprites`] filters sources and pairs PBR maps by suffix. Its internal
//!    `SourceFilePartition` accounts for every matched file as a primary or a paired
//!    channel. [`normalize_path_key`] and [`path_is_within`] support path comparisons
//!    for directory pruning and overwrite checks.
//! 3. [`decode_sprites`] decodes in parallel, reads Android `.9.png` guides, slices
//!    uniform grids, and expands frames and tags with a pure-Rust [Aseprite reader](aseprite).
//!    Ordered `[[sprite_rules]]` apply to sprite keys. A `<stem>.meta.toml` sidecar
//!    takes precedence for the fields it supplies.
//! 4. [`execute_build`] runs these stages and packs all channels into a shared layout.
//!    An optional BLAKE3 content-addressed [cache] reuses encoded textures and
//!    compatible layouts. [`BuildMode::Incremental`] uses previous placements to
//!    keep unchanged sprites' UVs stable where possible.
//! 5. [Encode](encode) PNG or lossless WebP files per mip, or store mip chains in
//!    KTX2 v2.0. KTX2 supports fixed-size `Texture2DArray` layers and pure-Rust
//!    BC4, BC5, BC6H, and BC7 compression. Per-page KTX2 also supports UASTC and
//!    ASTC 4×4 via the optional external `toktx` tool.
//!
//! # Publishing and reuse
//!
//! A [`BuildRequest`] with `dry_run` checks the layout, buffer limits, and output
//! paths without writing files. A full build protects inputs from overwrite and
//! publishes textures and metadata transactionally with rollback backups.
//! Compare snapshots with [`AtlasDiff`], generate typed sprite and animation IDs
//! with [`generate_rust_bindings`], or use [`unpack_atlas`] for lossless extraction
//! from supported page formats. Unpacking cannot recover pixels discarded during
//! trimming or precision lost to earlier processing.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod advise;
pub mod aseprite;
pub mod cache;
pub mod codegen;
pub mod diff;
pub mod discover;
pub mod encode;
pub mod error;
mod ktx2_format;
pub mod manifest;
pub mod paths;
pub mod preset;
pub mod publish;
pub mod unpack;

pub use advise::{
    AdvisorFinding, AdvisorReport, AssetMetrics, FindingKind, advise_decoded_assets,
    advise_directory, detect_pbr_channels,
};
pub use aseprite::{AsepriteDocument, AsepriteFrame, AsepriteTag, parse_aseprite};
pub use codegen::{generate_rust_bindings, write_rust_bindings_file};
pub use diff::{AtlasDiff, MovedSprite, ResizedSprite, estimate_gpu_bytes};
pub use discover::{
    DecodedAssetSet, DecodedSprite, DiscoveredAnimation, DiscoveredSprite, decode_sprites,
    discover_sprites, discovery_fingerprint,
};
pub use encode::{
    EncodedTexture, encode_ktx2, encode_ktx2_array, encode_ktx2_with_compression, encode_png,
    encode_rendered_page, encode_rendered_page_with_options, encode_webp,
};
pub use error::{PipelineError, Result};
pub use manifest::{
    AtlasSection, BuildMode, BuildSection, ChannelConfig, ChannelSemanticKind, CliOverrides,
    CompressionEffort, EmptySpriteKind, GpuCompression, GridSliceConfig, GutterModeKind, KeyMode,
    MetadataFormat, ObjectiveKind, OutputSection, PageGroupMode, PageShapeKind, PixelFormatKind,
    PngCompression, ProjectManifest, SamplingSection, SearchTier, SourceSection, SpriteRule,
    TextureFormat,
};
pub use paths::{
    canonicalize_clean, nearest_existing_ancestor, normalize_path_key, path_is_within,
};
pub use preset::AtlasPreset;
pub use publish::{
    BuildReport, BuildRequest, array_filename, execute_build, metadata_filename, page_filename,
};
pub use unpack::{UnpackOptions, UnpackReport, infer_atlas_name, load_atlas_file, unpack_atlas};
