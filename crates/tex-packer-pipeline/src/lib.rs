//! Workspace-internal build pipeline shared by `tex-packer-cli` and `tex-packer-gui`.
//!
//! Owns `atlas.toml` parsing & CLI override merging, deterministic asset discovery,
//! parallel multi-channel decoding, BLAKE3 build caching, incremental UV-stable layout,
//! PNG/WebP/KTX2 encoding, atlas diffing, and atomic output publishing.

#![forbid(unsafe_code)]

pub mod advise;
pub mod cache;
pub mod diff;
pub mod discover;
pub mod encode;
pub mod error;
pub mod manifest;
pub mod preset;
pub mod publish;

pub use advise::{
    AdvisorFinding, AdvisorReport, AssetMetrics, FindingKind, advise_decoded_assets,
    advise_directory, detect_pbr_channels,
};
pub use diff::{AtlasDiff, MovedSprite, ResizedSprite, estimate_gpu_bytes};
pub use discover::{
    DecodedAssetSet, DecodedSprite, DiscoveredSprite, decode_sprites, discover_sprites,
    discovery_fingerprint,
};
pub use encode::{EncodedTexture, encode_ktx2, encode_png, encode_rendered_page, encode_webp};
pub use error::{PipelineError, Result};
pub use manifest::{
    AtlasSection, BuildMode, BuildSection, ChannelConfig, ChannelSemanticKind, CliOverrides,
    EmptySpriteKind, GutterModeKind, KeyMode, MetadataFormat, ObjectiveKind, OutputSection,
    PageGroupMode, PageShapeKind, PixelFormatKind, PngCompression, ProjectManifest,
    SamplingSection, SearchTier, SourceSection, TextureFormat,
};
pub use preset::AtlasPreset;
pub use publish::{BuildReport, BuildRequest, execute_build, metadata_filename, page_filename};
