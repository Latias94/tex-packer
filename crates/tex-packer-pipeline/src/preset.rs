//! Six profiles for common renderer contracts and development workflows.
//!
//! Use [`AtlasPreset::build_manifest`] for a new project or [`AtlasPreset::apply_to`]
//! to update an existing configuration. Review [`AtlasPreset::contract_summary`]
//! before enabling features that require shader or UV support.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::manifest::{
    BuildMode, ChannelConfig, ChannelSemanticKind, MetadataFormat, PageShapeKind, PixelFormatKind,
    PngCompression, ProjectManifest, SearchTier, TextureFormat,
};

/// Coordinated layout, sampling, and output settings for a rendering workflow.
///
/// `FastDev` can speed up iteration while preserving the renderer's rotation
/// and trimming requirements.
///
/// ```
/// use tex_packer_pipeline::{AtlasPreset, BuildMode, SearchTier};
///
/// let mut project = AtlasPreset::Quad2d.build_manifest("art".into(), "out".into());
/// AtlasPreset::FastDev.apply_to(&mut project);
/// assert_eq!(project.build.mode, BuildMode::Incremental);
/// assert_eq!(project.atlas.search, SearchTier::Fast);
/// assert!(!project.atlas.allow_rotation);
/// assert!(!project.atlas.trim);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AtlasPreset {
    /// Upright, untrimmed quads with alpha bleed and one mip level for renderers
    /// such as Bevy's `TextureAtlasLayout` or Godot's `AtlasTexture`.
    Quad2d,
    /// Full-featured 2D runtimes supporting 90° rotated UVs and trim offsets (PixiJS, Phaser, custom UV).
    Sprite2d,
    /// Nearest-neighbor pixel art with a one-pixel gap, no rotation, and no alpha bleed.
    PixelArt,
    /// Zoomable 2D / 2.5D sprites with per-sprite mip chains, 4×4 GPU block alignment, and POT pages.
    /// Keeps straight alpha by default (enable premultiplied alpha only if your shader expects PMA).
    Mip2d,
    /// Upright PBR maps sharing a 4×4-aligned layout and KTX2 mip chains.
    /// Keeps existing multi-channel sets or configures albedo and `_n` normals.
    PbrMulti,
    /// Fast local iteration with incremental layout reuse, one mip level, and fast PNG encoding.
    /// Preserves your existing engine contract (`allow_rotation`, `trim`, `channels`, `premultiplied_alpha`).
    FastDev,
}

impl AtlasPreset {
    /// All six profiles in display order for selectors and help text.
    pub const ALL: &'static [AtlasPreset] = &[
        AtlasPreset::Quad2d,
        AtlasPreset::Sprite2d,
        AtlasPreset::PixelArt,
        AtlasPreset::Mip2d,
        AtlasPreset::PbrMulti,
        AtlasPreset::FastDev,
    ];

    /// Stable command-line identifier, such as `quad-2d`.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Quad2d => "quad-2d",
            Self::Sprite2d => "sprite-2d",
            Self::PixelArt => "pixel-art",
            Self::Mip2d => "mip-2d",
            Self::PbrMulti => "pbr-multi",
            Self::FastDev => "fast-dev",
        }
    }

    /// Concise human-readable label for GUI selectors and reports.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Quad2d => "Quad 2D (Bevy / Godot-safe)",
            Self::Sprite2d => "Sprite 2D (PixiJS / Phaser / Custom UV)",
            Self::PixelArt => "Pixel Art (Nearest-neighbor)",
            Self::Mip2d => "Mipmapped 2D / 2.5D (4×4 GPU-aligned)",
            Self::PbrMulti => "Multi-Channel PBR (Albedo + Normal/ORM)",
            Self::FastDev => "Fast Dev (Incremental Watch)",
        }
    }

    /// One-line renderer contract explanation shown in CLI/GUI tooltips.
    pub const fn contract_summary(self) -> &'static str {
        match self {
            Self::Quad2d => {
                "Upright & untrimmed quads with anti-fringe bleed (PNG). Zero rotation/offset surprises."
            }
            Self::Sprite2d => {
                "Enables 90° rotation, alpha trim & dedup with anti-fringe bleed (PNG + TP-Array)."
            }
            Self::PixelArt => {
                "Disables bleed, mipmaps & rotation for razor-sharp Nearest filtering (PNG)."
            }
            Self::Mip2d => {
                "4-level per-sprite mipmaps, 4 px extrude, 4×4 block align, POT KTX2 (straight alpha)."
            }
            Self::PbrMulti => {
                "Shared PBR layout (normal maps kept upright), 4-level mips, 4×4 align, KTX2."
            }
            Self::FastDev => {
                "Fast tier + incremental UV-stable BLAKE3 cache (keeps your rotation/trim/PBR contract)."
            }
        }
    }

    /// Applies this preset cleanly onto an existing [`ProjectManifest`] without discarding
    /// `sources`, `output.dir`, `atlas.name`, or custom `max_width`/`max_height` unless needed.
    pub fn apply_to(self, manifest: &mut ProjectManifest) {
        match self {
            Self::Quad2d => {
                manifest.atlas.shape = PageShapeKind::Free;
                manifest.atlas.fixed_size = false;
                manifest.atlas.border = 0;
                manifest.atlas.gap = 2;
                manifest.atlas.extrude = 1;
                manifest.atlas.align = 1;
                manifest.atlas.allow_rotation = false;
                manifest.atlas.trim = false;
                manifest.atlas.deduplicate = true;
                manifest.atlas.extract_polygons = false;
                manifest.atlas.search = SearchTier::Balanced;
                manifest.sampling.mip_levels = 1;
                manifest.sampling.alpha_bleed = true;
                manifest.sampling.premultiplied_alpha = false;
                manifest.sampling.block_align = None;
                manifest.output.texture = TextureFormat::Png;
                manifest.output.png_compression = PngCompression::Default;
                manifest.output.metadata = vec![MetadataFormat::Native];
                manifest.build.mode = BuildMode::Reproducible;
            }
            Self::Sprite2d => {
                manifest.atlas.shape = PageShapeKind::Free;
                manifest.atlas.fixed_size = false;
                manifest.atlas.border = 0;
                manifest.atlas.gap = 2;
                manifest.atlas.extrude = 1;
                manifest.atlas.align = 1;
                manifest.atlas.allow_rotation = true;
                manifest.atlas.trim = true;
                manifest.atlas.deduplicate = true;
                manifest.atlas.extract_polygons = false;
                manifest.atlas.search = SearchTier::Balanced;
                manifest.sampling.mip_levels = 1;
                manifest.sampling.alpha_bleed = true;
                manifest.sampling.premultiplied_alpha = false;
                manifest.sampling.block_align = None;
                manifest.output.texture = TextureFormat::Png;
                manifest.output.png_compression = PngCompression::Default;
                manifest.output.metadata = vec![MetadataFormat::Native, MetadataFormat::TpArray];
                manifest.build.mode = BuildMode::Reproducible;
            }
            Self::PixelArt => {
                manifest.atlas.shape = PageShapeKind::Free;
                manifest.atlas.fixed_size = false;
                manifest.atlas.border = 0;
                manifest.atlas.gap = 1;
                manifest.atlas.extrude = 0;
                manifest.atlas.align = 1;
                manifest.atlas.allow_rotation = false;
                manifest.atlas.trim = true;
                manifest.atlas.deduplicate = true;
                manifest.atlas.extract_polygons = false;
                manifest.atlas.search = SearchTier::Balanced;
                manifest.sampling.mip_levels = 1;
                manifest.sampling.alpha_bleed = false;
                manifest.sampling.premultiplied_alpha = false;
                manifest.sampling.block_align = None;
                manifest.output.texture = TextureFormat::Png;
                manifest.output.png_compression = PngCompression::Default;
                manifest.output.metadata = vec![MetadataFormat::Native];
                manifest.build.mode = BuildMode::Reproducible;
            }
            Self::Mip2d => {
                manifest.atlas.shape = PageShapeKind::PowerOfTwo;
                manifest.atlas.fixed_size = false;
                manifest.atlas.border = 0;
                manifest.atlas.gap = 4;
                manifest.atlas.extrude = 4;
                manifest.atlas.align = 4;
                manifest.atlas.allow_rotation = true;
                manifest.atlas.trim = true;
                manifest.atlas.deduplicate = true;
                manifest.atlas.extract_polygons = false;
                manifest.atlas.search = SearchTier::Thorough;
                manifest.sampling.mip_levels = 4;
                manifest.sampling.alpha_bleed = true;
                // Premultiplied alpha is a shader blend-mode contract; never force it silently.
                manifest.sampling.premultiplied_alpha = false;
                manifest.sampling.block_align = Some(4);
                manifest.output.texture = TextureFormat::Ktx2;
                manifest.output.metadata = vec![MetadataFormat::Native];
                manifest.build.mode = BuildMode::Reproducible;
            }
            Self::PbrMulti => {
                manifest.atlas.shape = PageShapeKind::PowerOfTwo;
                manifest.atlas.fixed_size = false;
                manifest.atlas.border = 0;
                manifest.atlas.gap = 4;
                manifest.atlas.extrude = 4;
                manifest.atlas.align = 4;
                // Core keeps normal maps upright automatically when semantic = Normal.
                manifest.atlas.allow_rotation = false;
                manifest.atlas.trim = true;
                manifest.atlas.deduplicate = true;
                manifest.atlas.extract_polygons = false;
                manifest.atlas.search = SearchTier::Thorough;
                manifest.sampling.mip_levels = 4;
                manifest.sampling.alpha_bleed = true;
                manifest.sampling.premultiplied_alpha = false;
                manifest.sampling.block_align = Some(4);
                manifest.output.texture = TextureFormat::Ktx2;
                manifest.output.metadata = vec![MetadataFormat::Native];
                manifest.build.mode = BuildMode::Reproducible;
                if manifest.channels.len() <= 1 {
                    manifest.channels = vec![
                        ChannelConfig {
                            name: "albedo".into(),
                            semantic: ChannelSemanticKind::Albedo,
                            format: PixelFormatKind::Rgba8,
                            suffix: None,
                            default_fill: None,
                        },
                        ChannelConfig {
                            name: "normal".into(),
                            semantic: ChannelSemanticKind::Normal,
                            format: PixelFormatKind::Rgb8,
                            suffix: Some("_n".into()),
                            default_fill: None,
                        },
                    ];
                }
            }
            Self::FastDev => {
                // Intentionally preserves engine contract fields (`allow_rotation`, `trim`,
                // `channels`, `premultiplied_alpha`, `shape`) while switching to fast iteration.
                manifest.atlas.search = SearchTier::Fast;
                manifest.sampling.mip_levels = 1;
                manifest.sampling.alpha_bleed = false;
                manifest.sampling.block_align = None;
                manifest.output.texture = TextureFormat::Png;
                manifest.output.png_compression = PngCompression::Fast;
                manifest.build.mode = BuildMode::Incremental;
                if manifest.build.cache_dir.is_none() {
                    manifest.build.cache_dir = Some(PathBuf::from(".tex-packer-cache"));
                }
            }
        }
        manifest.normalize_output_constraints();
    }

    /// Constructs a ready-to-build [`ProjectManifest`] from this preset and source/output paths.
    pub fn build_manifest(self, source_root: PathBuf, output_dir: PathBuf) -> ProjectManifest {
        let mut manifest = ProjectManifest::ad_hoc(source_root, output_dir);
        self.apply_to(&mut manifest);
        manifest
    }
}

impl fmt::Display for AtlasPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl FromStr for AtlasPreset {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "quad-2d" | "quad2d" | "bevy" | "godot" => Ok(Self::Quad2d),
            "sprite-2d" | "sprite2d" | "ui" | "ui-2d" | "pixi" | "phaser" => Ok(Self::Sprite2d),
            "pixel-art" | "pixelart" | "pixel" => Ok(Self::PixelArt),
            "mip-2d" | "mip2d" | "gpu-mip" | "gpu_mip" => Ok(Self::Mip2d),
            "pbr-multi" | "pbrmulti" | "pbr" | "pbr-3d" => Ok(Self::PbrMulti),
            "fast-dev" | "fastdev" | "fast_dev" | "dev" => Ok(Self::FastDev),
            other => Err(format!(
                "unknown preset '{other}' (expected one of: quad-2d, sprite-2d, pixel-art, mip-2d, pbr-multi, fast-dev)"
            )),
        }
    }
}
