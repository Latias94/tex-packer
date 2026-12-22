//! Workspace-internal build pipeline shared by `tex-packer-cli` and `tex-packer-gui`.
//!
//! Owns `atlas.toml` parsing & CLI override merging, deterministic asset discovery,
//! parallel multi-channel decoding, BLAKE3 build caching, incremental UV-stable layout,
//! PNG/WebP/KTX2 encoding, atlas diffing, and atomic output publishing.

#![forbid(unsafe_code)]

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
    discover_sprites, discovery_fingerprint, normalize_path_key, path_is_within,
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
pub use preset::AtlasPreset;
pub use publish::{
    BuildReport, BuildRequest, array_filename, execute_build, metadata_filename, page_filename,
};
pub use unpack::{UnpackOptions, UnpackReport, infer_atlas_name, load_atlas_file, unpack_atlas};
