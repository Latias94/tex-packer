use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use notify::{EventKind, RecursiveMode, Watcher};
use serde::Serialize;
use tex_packer_core::{Atlas, Search};
use tex_packer_pipeline::discover::{decode_sprites, discover_sprites};
use tex_packer_pipeline::{
    AtlasDiff, AtlasPreset, BuildMode, BuildReport, BuildRequest, CliOverrides, CompressionEffort,
    FindingKind, GpuCompression, KeyMode, MetadataFormat, ObjectiveKind, PageGroupMode,
    PageShapeKind, ProjectManifest, SearchTier, TextureFormat, UnpackOptions, advise_directory,
    canonicalize_clean, estimate_gpu_bytes, execute_build, generate_rust_bindings,
    infer_atlas_name, load_atlas_file, nearest_existing_ancestor, normalize_path_key,
    path_is_within, unpack_atlas, write_rust_bindings_file,
};

#[derive(Parser, Debug)]
#[command(
    name = "tex-packer",
    version,
    about = "GPU-aware texture atlas compiler, inspector, differ, and benchmark tool"
)]
struct Cli {
    /// Emit machine-readable JSON output where supported.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Build an atlas from a declarative `atlas.toml` project manifest.
    Build {
        /// Path to `atlas.toml` manifest.
        #[arg(default_value = "atlas.toml")]
        manifest: PathBuf,
        /// Perform full validation, discovery, and layout with ZERO filesystem writes.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        overrides: OverrideArgs,
    },

    /// Ad-hoc pack an input image folder (or single file) without an `atlas.toml`.
    Pack {
        /// Input directory or image file.
        input: PathBuf,
        /// Output directory for packed textures and metadata.
        #[arg(short, long, default_value = "out")]
        output: PathBuf,
        /// Automatically inspect the input assets and select a recommended preset & page cap before packing.
        #[arg(long)]
        auto: bool,
        /// Perform full validation, discovery, and layout with ZERO filesystem writes.
        #[arg(long)]
        dry_run: bool,
        /// Save the resolved configuration to a reusable `atlas.toml` file (skipped during `--dry-run`).
        #[arg(long)]
        save_manifest: Option<PathBuf>,
        #[command(flatten)]
        overrides: OverrideArgs,
    },

    /// Inspect an input sprite folder and recommend an optimal, explainable atlas configuration.
    Advise {
        /// Input directory of images (or single image file).
        input: PathBuf,
        /// Target output directory to embed when generating a manifest with `--write`.
        #[arg(short, long, default_value = "out")]
        output: PathBuf,
        /// Optionally write the recommended configuration directly to an `atlas.toml` file.
        #[arg(long)]
        write: Option<PathBuf>,
        /// Overwrite existing file when `--write` is used.
        #[arg(long)]
        force: bool,
    },

    /// Validate `atlas.toml`, verify all inputs and constraints, and report metrics with ZERO disk writes.
    Check {
        /// Path to `atlas.toml` manifest.
        #[arg(default_value = "atlas.toml")]
        manifest: PathBuf,
        #[command(flatten)]
        overrides: OverrideArgs,
    },

    /// Watch `atlas.toml` and its source folders, incrementally rebuilding on changes.
    Watch {
        /// Path to `atlas.toml` manifest.
        #[arg(default_value = "atlas.toml")]
        manifest: PathBuf,
        /// Debounce settle interval in milliseconds.
        #[arg(long, default_value_t = 200)]
        debounce_ms: u64,
        #[command(flatten)]
        overrides: OverrideArgs,
    },

    /// Inspect a native v4 atlas JSON or compact binary `.atlas.bin` document.
    Inspect {
        /// Path to native v4 `.json` or binary `.atlas.bin` file.
        atlas: PathBuf,
        /// List every logical sprite entry.
        #[arg(long)]
        sprites: bool,
    },

    /// Compare two native v4 atlas JSON or binary `.atlas.bin` documents.
    Diff {
        /// Baseline native v4 `.json` or `.atlas.bin` file.
        old: PathBuf,
        /// New native v4 `.json` or `.atlas.bin` file.
        new: PathBuf,
        /// Exit with non-zero code (2) if any difference is detected.
        #[arg(long)]
        fail_on_change: bool,
    },

    /// Generate strongly typed Rust `SpriteId` (and `AnimationId`) bindings from an atlas file.
    Codegen {
        /// Path to native v4 `.json` or compact binary `.atlas.bin` file.
        atlas: PathBuf,
        /// Output `.rs` file path (prints to stdout when omitted).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Optional atlas constant name embedded in generated code.
        #[arg(long)]
        name: Option<String>,
    },

    /// Unpack an atlas back into individual PNG sprites (un-rotates and restores canvas size).
    Unpack {
        /// Path to native v4 `.json` or compact binary `.atlas.bin` file.
        atlas: PathBuf,
        /// Output directory for extracted `.png` files.
        #[arg(short, long, default_value = "unpacked")]
        output: PathBuf,
        /// Optional directory containing packed page textures (defaults to metadata directory).
        #[arg(long)]
        pages_dir: Option<PathBuf>,
        /// Optional explicit atlas filename stem when locating texture pages.
        #[arg(long)]
        name: Option<String>,
        /// Optional explicit texture container format (`png` / `webp` / `ktx2`) to disambiguate mixed outputs.
        #[arg(long, value_enum)]
        format: Option<TextureArg>,
        /// Explicitly select single-file KTX2 `Texture2DArray` (`true`) or per-page textures (`false`).
        #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
        texture_array: Option<bool>,
        /// Write tight cropped dimensions instead of restoring full original canvas bounds.
        #[arg(long)]
        trimmed: bool,
        /// Channel index to unpack (`0` = primary albedo).
        #[arg(long, default_value_t = 0)]
        channel: usize,
    },

    /// Benchmark offline layout tiers (`Fast`, `Balanced`, `Thorough`, optional `Insane`) on an input folder.
    ///
    /// Image discovery and decoding occur once before timers start so layout timing is isolated.
    Bench {
        /// Input directory of images.
        input: PathBuf,
        /// Also benchmark the `Insane` metaheuristic tier.
        #[arg(long)]
        include_insane: bool,
        #[command(flatten)]
        overrides: OverrideArgs,
    },

    /// Generate a starter `atlas.toml` project manifest.
    Init {
        /// Output path for the new manifest.
        #[arg(default_value = "atlas.toml")]
        path: PathBuf,
        /// Source sprites root directory to reference in `[[sources]]`.
        #[arg(long, default_value = "sprites")]
        sprites: PathBuf,
        /// Output directory to reference in `[output]`.
        #[arg(long, default_value = "out")]
        output: PathBuf,
        /// Apply a named engine-contract preset (quad-2d, sprite-2d, pixel-art, mip-2d, pbr-multi, fast-dev).
        #[arg(long, value_enum)]
        preset: Option<PresetArg>,
        /// Inspect the `--sprites` directory and auto-generate a tailored manifest.
        #[arg(long)]
        auto: bool,
        /// Overwrite existing file.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args, Debug, Default, Clone)]
struct OverrideArgs {
    /// Apply a named engine-contract preset BEFORE individual flag overrides.
    #[arg(long, value_enum)]
    preset: Option<PresetArg>,
    /// Base output filename stem (default: `atlas`).
    #[arg(long)]
    name: Option<String>,
    /// Override output directory (for `build`/`watch`/`check`).
    #[arg(long)]
    output_dir: Option<PathBuf>,
    /// Maximum page width in pixels (hard upper bound).
    #[arg(long)]
    max_width: Option<u32>,
    /// Maximum page height in pixels (hard upper bound).
    #[arg(long)]
    max_height: Option<u32>,
    /// Force every page to the largest legal size under `--max-width`/`--max-height` and `--shape`.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    fixed_size: Option<bool>,
    /// Page shape constraint.
    #[arg(long, value_enum)]
    shape: Option<ShapeArg>,
    /// Step size when `--shape multiple-of` is used.
    #[arg(long)]
    multiple_of: Option<u32>,
    /// Outer page border margin in pixels.
    #[arg(long)]
    border: Option<u32>,
    /// Inter-sprite gap in pixels.
    #[arg(long)]
    gap: Option<u32>,
    /// Edge extrusion pixels around each sprite.
    #[arg(long)]
    extrude: Option<u32>,
    /// Block alignment in pixels (e.g. 4 for BCn/ETC/ASTC).
    #[arg(long)]
    align: Option<u32>,

    /// Allow 90-degree clockwise sprite rotation (`--allow-rotation false` disables).
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        overrides_with = "no_rotation"
    )]
    allow_rotation: Option<bool>,
    /// Disable 90-degree sprite rotation.
    #[arg(long = "no-rotation", overrides_with = "allow_rotation")]
    no_rotation: bool,

    /// Trim transparent borders (`--trim false` disables).
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        overrides_with = "no_trim"
    )]
    trim: Option<bool>,
    /// Disable transparent border trimming.
    #[arg(long = "no-trim", overrides_with = "trim")]
    no_trim: bool,

    /// Alpha threshold (`0..=255`) used when trimming.
    #[arg(long)]
    trim_threshold: Option<u8>,

    /// Deduplicate identical trimmed sprite contents (`--deduplicate false` disables).
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        overrides_with = "no_deduplicate"
    )]
    deduplicate: Option<bool>,
    /// Disable pixel-exact deduplication.
    #[arg(long = "no-deduplicate", overrides_with = "deduplicate")]
    no_deduplicate: bool,

    /// Deterministic offline layout search tier.
    #[arg(long, value_enum)]
    search: Option<SearchArg>,
    /// Optimization objective.
    #[arg(long, value_enum)]
    objective: Option<ObjectiveArg>,
    /// Hard upper bound on emitted page count.
    #[arg(long)]
    max_pages: Option<u32>,

    /// Extract tight convex sprite polygons into metadata.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    extract_polygons: Option<bool>,
    /// Outward safety margin in pixels applied to extracted tight polygons (e.g. `0.5`).
    #[arg(long)]
    polygon_inflate: Option<f32>,

    /// Number of per-sprite mipmap levels (`>= 1`).
    #[arg(long)]
    mip_levels: Option<u32>,
    /// Bleed opaque RGB colors into transparent pixels to avoid dark fringes.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    alpha_bleed: Option<bool>,
    /// Alpha threshold (`0..=255`) for alpha bleed and secondary-channel alpha masking.
    #[arg(long)]
    bleed_threshold: Option<u8>,
    /// Use primary channel alpha to mask secondary PBR channel dilation & mip downsampling.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    mask_secondary_channels: Option<bool>,
    /// Premultiply sRGB color channels by alpha.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    premultiplied_alpha: Option<bool>,
    /// Force GPU block alignment (e.g. 4 or 8).
    #[arg(long)]
    block_align: Option<u32>,

    /// Output texture container format (`ktx2` supports uncompressed or pure-Rust BCn + Texture2DArray).
    #[arg(long, value_enum)]
    texture: Option<TextureArg>,
    /// Pack all pages per channel into one single-file KTX2 `Texture2DArray` (requires `--texture ktx2 --fixed-size`).
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    texture_array: Option<bool>,
    /// GPU block compression for KTX2 outputs (`none`, `auto`, `bc4`, `bc5`, `bc6h`, `bc7`, `uastc`, `astc4x4`).
    #[arg(long, value_enum)]
    compression: Option<CompressionArg>,
    /// Pure-Rust BCn compression effort (`fast`, `balanced`, `quality`).
    #[arg(long, value_enum)]
    compression_effort: Option<CompressionEffortArg>,
    /// Metadata output formats (comma-separated or repeated: `native`, `binary`, `rust`, `tp-hash`, `tp-array`).
    #[arg(long, value_enum, value_delimiter = ',')]
    metadata: Option<Vec<MetadataArg>>,
    /// Build mode (`reproducible` or `incremental`).
    #[arg(long, value_enum)]
    build_mode: Option<BuildModeArg>,
    /// Directory for BLAKE3 content-addressed build cache.
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// Sprite key naming strategy.
    #[arg(long, value_enum)]
    key_mode: Option<KeyModeArg>,
    /// Automatic co-page affinity grouping mode (`none`, `source`, `parent-dir`, `top-dir`).
    #[arg(long, value_enum)]
    page_group_mode: Option<PageGroupModeArg>,
    /// Traverse source directories recursively (`--recursive false` or `--no-recursive`).
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        overrides_with = "no_recursive"
    )]
    recursive: Option<bool>,
    /// Disable recursive directory traversal.
    #[arg(long = "no-recursive", overrides_with = "recursive")]
    no_recursive: bool,
}

impl OverrideArgs {
    fn into_cli_overrides(self) -> CliOverrides {
        CliOverrides {
            name: self.name,
            output_dir: self.output_dir,
            max_width: self.max_width,
            max_height: self.max_height,
            fixed_size: self.fixed_size,
            shape: self.shape.map(Into::into),
            multiple_of: self.multiple_of,
            border: self.border,
            gap: self.gap,
            extrude: self.extrude,
            align: self.align,
            allow_rotation: if self.no_rotation {
                Some(false)
            } else {
                self.allow_rotation
            },
            trim: if self.no_trim { Some(false) } else { self.trim },
            trim_threshold: self.trim_threshold,
            deduplicate: if self.no_deduplicate {
                Some(false)
            } else {
                self.deduplicate
            },
            search: self.search.map(Into::into),
            objective: self.objective.map(Into::into),
            max_pages: self.max_pages,
            extract_polygons: self.extract_polygons,
            polygon_inflate: self.polygon_inflate,
            mip_levels: self.mip_levels,
            alpha_bleed: self.alpha_bleed,
            bleed_threshold: self.bleed_threshold,
            mask_secondary_channels: self.mask_secondary_channels,
            premultiplied_alpha: self.premultiplied_alpha,
            block_align: self.block_align,
            texture: self.texture.map(Into::into),
            texture_array: self.texture_array,
            compression: self.compression.map(Into::into),
            compression_effort: self.compression_effort.map(Into::into),
            metadata: self
                .metadata
                .map(|v| v.into_iter().map(Into::into).collect()),
            build_mode: self.build_mode.map(Into::into),
            cache_dir: self.cache_dir,
            key_mode: self.key_mode.map(Into::into),
            page_group_mode: self.page_group_mode.map(Into::into),
            recursive: if self.no_recursive {
                Some(false)
            } else {
                self.recursive
            },
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum PresetArg {
    #[value(name = "quad-2d", alias = "bevy", alias = "godot")]
    Quad2d,
    #[value(name = "sprite-2d", alias = "ui", alias = "pixi", alias = "phaser")]
    Sprite2d,
    #[value(name = "pixel-art", alias = "pixel")]
    PixelArt,
    #[value(name = "mip-2d", alias = "gpu-mip")]
    Mip2d,
    #[value(name = "pbr-multi", alias = "pbr")]
    PbrMulti,
    #[value(name = "fast-dev", alias = "dev")]
    FastDev,
}
impl From<PresetArg> for AtlasPreset {
    fn from(v: PresetArg) -> Self {
        match v {
            PresetArg::Quad2d => Self::Quad2d,
            PresetArg::Sprite2d => Self::Sprite2d,
            PresetArg::PixelArt => Self::PixelArt,
            PresetArg::Mip2d => Self::Mip2d,
            PresetArg::PbrMulti => Self::PbrMulti,
            PresetArg::FastDev => Self::FastDev,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum ShapeArg {
    Free,
    #[value(name = "power-of-two", alias = "pow2")]
    PowerOfTwo,
    Square,
    #[value(name = "power-of-two-square", alias = "pow2-square")]
    PowerOfTwoSquare,
    #[value(name = "multiple-of")]
    MultipleOf,
}
impl From<ShapeArg> for PageShapeKind {
    fn from(v: ShapeArg) -> Self {
        match v {
            ShapeArg::Free => Self::Free,
            ShapeArg::PowerOfTwo => Self::PowerOfTwo,
            ShapeArg::Square => Self::Square,
            ShapeArg::PowerOfTwoSquare => Self::PowerOfTwoSquare,
            ShapeArg::MultipleOf => Self::MultipleOf,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum SearchArg {
    Fast,
    Balanced,
    Thorough,
    Insane,
}
impl From<SearchArg> for SearchTier {
    fn from(v: SearchArg) -> Self {
        match v {
            SearchArg::Fast => Self::Fast,
            SearchArg::Balanced => Self::Balanced,
            SearchArg::Thorough => Self::Thorough,
            SearchArg::Insane => Self::Insane,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum ObjectiveArg {
    #[value(name = "minimize-pages", alias = "pages")]
    Pages,
    #[value(name = "minimize-area", alias = "area")]
    Area,
    #[value(name = "minimize-gpu-bytes", alias = "gpu-bytes")]
    GpuBytes,
}
impl From<ObjectiveArg> for ObjectiveKind {
    fn from(v: ObjectiveArg) -> Self {
        match v {
            ObjectiveArg::Pages => Self::MinimizePages,
            ObjectiveArg::Area => Self::MinimizeArea,
            ObjectiveArg::GpuBytes => Self::MinimizeGpuBytes,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum TextureArg {
    Png,
    Webp,
    Ktx2,
}
impl From<TextureArg> for TextureFormat {
    fn from(v: TextureArg) -> Self {
        match v {
            TextureArg::Png => Self::Png,
            TextureArg::Webp => Self::Webp,
            TextureArg::Ktx2 => Self::Ktx2,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CompressionArg {
    None,
    Auto,
    Bc4,
    Bc5,
    Bc6h,
    Bc7,
    Uastc,
    Astc4x4,
}
impl From<CompressionArg> for GpuCompression {
    fn from(v: CompressionArg) -> Self {
        match v {
            CompressionArg::None => Self::None,
            CompressionArg::Auto => Self::Auto,
            CompressionArg::Bc4 => Self::Bc4,
            CompressionArg::Bc5 => Self::Bc5,
            CompressionArg::Bc6h => Self::Bc6h,
            CompressionArg::Bc7 => Self::Bc7,
            CompressionArg::Uastc => Self::Uastc,
            CompressionArg::Astc4x4 => Self::Astc4x4,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CompressionEffortArg {
    Fast,
    Balanced,
    Quality,
}
impl From<CompressionEffortArg> for CompressionEffort {
    fn from(v: CompressionEffortArg) -> Self {
        match v {
            CompressionEffortArg::Fast => Self::Fast,
            CompressionEffortArg::Balanced => Self::Balanced,
            CompressionEffortArg::Quality => Self::Quality,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum MetadataArg {
    Native,
    Binary,
    Rust,
    #[value(name = "tp-hash")]
    TpHash,
    #[value(name = "tp-array")]
    TpArray,
}
impl From<MetadataArg> for MetadataFormat {
    fn from(v: MetadataArg) -> Self {
        match v {
            MetadataArg::Native => Self::Native,
            MetadataArg::Binary => Self::Binary,
            MetadataArg::Rust => Self::Rust,
            MetadataArg::TpHash => Self::TpHash,
            MetadataArg::TpArray => Self::TpArray,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum BuildModeArg {
    Reproducible,
    Incremental,
}
impl From<BuildModeArg> for BuildMode {
    fn from(v: BuildModeArg) -> Self {
        match v {
            BuildModeArg::Reproducible => Self::Reproducible,
            BuildModeArg::Incremental => Self::Incremental,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum KeyModeArg {
    #[value(name = "relative-stem")]
    RelativeStem,
    #[value(name = "relative-path")]
    RelativePath,
    #[value(name = "file-stem")]
    FileStem,
}
impl From<KeyModeArg> for KeyMode {
    fn from(v: KeyModeArg) -> Self {
        match v {
            KeyModeArg::RelativeStem => Self::RelativeStem,
            KeyModeArg::RelativePath => Self::RelativePath,
            KeyModeArg::FileStem => Self::FileStem,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum PageGroupModeArg {
    Auto,
    None,
    Source,
    #[value(name = "parent-dir")]
    ParentDir,
    #[value(name = "top-dir")]
    TopDir,
}
impl From<PageGroupModeArg> for PageGroupMode {
    fn from(v: PageGroupModeArg) -> Self {
        match v {
            PageGroupModeArg::Auto => Self::Auto,
            PageGroupModeArg::None => Self::None,
            PageGroupModeArg::Source => Self::Source,
            PageGroupModeArg::ParentDir => Self::ParentDir,
            PageGroupModeArg::TopDir => Self::TopDir,
        }
    }
}

#[derive(Serialize)]
struct BuildJsonSummary {
    dry_run: bool,
    pages: usize,
    sprites: usize,
    unique_regions: usize,
    channels: usize,
    estimated_gpu_bytes: u128,
    cache_hit_layout: bool,
    reused_pages: usize,
    reencoded_pages: usize,
    elapsed_ms: u64,
    planned_files: Vec<PathBuf>,
    written_files: Vec<PathBuf>,
    removed_stale_files: Vec<PathBuf>,
    diff: Option<AtlasDiff>,
}

impl BuildJsonSummary {
    fn from_report(r: &BuildReport) -> Self {
        Self {
            dry_run: r.dry_run,
            pages: r.atlas.pages().len(),
            sprites: r.atlas.sprite_infos().len(),
            unique_regions: r.atlas.regions().len(),
            channels: r.atlas.channels().len(),
            estimated_gpu_bytes: estimate_gpu_bytes(&r.atlas),
            cache_hit_layout: r.cache_hit_layout,
            reused_pages: r.reused_pages,
            reencoded_pages: r.reencoded_pages,
            elapsed_ms: r.elapsed_ms,
            planned_files: r.planned_files.clone(),
            written_files: r.written_files.clone(),
            removed_stale_files: r.removed_stale_files.clone(),
            diff: r.diff_from_previous.clone(),
        }
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_target(false)
        .init();

    let cli = Cli::parse();
    match run(cli) {
        Ok(exit_code) => {
            if exit_code != 0 {
                std::process::exit(exit_code);
            }
        }
        Err(err) => {
            eprintln!("error: {err:#}");
            std::process::exit(1);
        }
    }
}

fn run(cli: Cli) -> Result<i32> {
    let as_json = cli.json;
    match cli.command {
        Command::Build {
            manifest,
            dry_run,
            overrides,
        } => {
            let (proj, base_dir) = load_manifest_with_overrides(&manifest, overrides)?;
            let report = execute_build(BuildRequest {
                manifest: &proj,
                base_dir: &base_dir,
                dry_run,
                cancel: None,
                preloaded_assets: None,
                retain_rendered_pages: false,
            })?;
            print_build_report(&report, as_json)?;
            Ok(0)
        }

        Command::Pack {
            input,
            output,
            auto,
            dry_run,
            save_manifest,
            overrides,
        } => {
            let mut proj = if auto {
                advise_directory(&input, output)?.recommended_manifest
            } else {
                ProjectManifest::ad_hoc(input, output)
            };
            if let Some(preset) = overrides.preset {
                AtlasPreset::from(preset).apply_to(&mut proj);
            }
            proj.apply_overrides(&overrides.into_cli_overrides());
            proj.validate()?;

            let cwd = std::env::current_dir().context("resolve current directory")?;
            let report = tex_packer_pipeline::publish::execute_build_with_manifest(
                BuildRequest {
                    manifest: &proj,
                    base_dir: &cwd,
                    dry_run,
                    cancel: None,
                    preloaded_assets: None,
                    retain_rendered_pages: false,
                },
                save_manifest.as_deref(),
            )?;

            print_build_report(&report, as_json)?;
            Ok(0)
        }

        Command::Advise {
            input,
            output,
            write,
            force,
        } => {
            run_advise(&input, output, write.as_deref(), force, as_json)?;
            Ok(0)
        }

        Command::Check {
            manifest,
            overrides,
        } => {
            let (proj, base_dir) = load_manifest_with_overrides(&manifest, overrides)?;
            let report = execute_build(BuildRequest {
                manifest: &proj,
                base_dir: &base_dir,
                dry_run: true,
                cancel: None,
                preloaded_assets: None,
                retain_rendered_pages: false,
            })?;
            print_build_report(&report, as_json)?;
            Ok(0)
        }

        Command::Watch {
            manifest,
            debounce_ms,
            overrides,
        } => {
            run_watch(&manifest, overrides, debounce_ms, as_json)?;
            Ok(0)
        }

        Command::Inspect { atlas, sprites } => {
            run_inspect(&atlas, sprites, as_json)?;
            Ok(0)
        }

        Command::Diff {
            old,
            new,
            fail_on_change,
        } => {
            let old_atlas = load_atlas_json(&old)?;
            let new_atlas = load_atlas_json(&new)?;
            let diff = AtlasDiff::compute(&old_atlas, &new_atlas);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&diff)?);
            } else if diff.is_empty() {
                println!("No differences detected.");
            } else {
                print!("{diff}");
            }
            if fail_on_change && !diff.is_empty() {
                Ok(2)
            } else {
                Ok(0)
            }
        }

        Command::Codegen {
            atlas,
            output,
            name,
        } => {
            if let Some(out_path) = output {
                write_rust_bindings_file(&atlas, &out_path, name.as_deref())?;
                let loaded = load_atlas_json(&atlas)?;
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "output": out_path,
                            "sprites": loaded.sprite_infos().len(),
                            "animations": loaded.animations().len(),
                        }))?
                    );
                } else {
                    println!(
                        "Generated Rust bindings ({} sprites, {} animations) -> {}",
                        loaded.sprite_infos().len(),
                        loaded.animations().len(),
                        out_path.display()
                    );
                }
            } else {
                let loaded = load_atlas_json(&atlas)?;
                let atlas_name = name.unwrap_or_else(|| infer_atlas_name(&atlas));
                let code = generate_rust_bindings(&loaded, &atlas_name);
                print!("{code}");
            }
            Ok(0)
        }

        Command::Unpack {
            atlas,
            output,
            pages_dir,
            name,
            format,
            texture_array,
            trimmed,
            channel,
        } => {
            let report = unpack_atlas(
                &atlas,
                &UnpackOptions {
                    output_dir: output.clone(),
                    pages_dir,
                    atlas_name: name,
                    texture_format: format.map(Into::into),
                    texture_array,
                    keep_trimmed: trimmed,
                    channel_index: channel,
                },
            )?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "sprites_written": report.sprites_written,
                        "output_dir": output,
                        "files": report.written_files,
                    }))?
                );
            } else {
                println!(
                    "Unpacked {} sprite(s) into {}",
                    report.sprites_written,
                    output.display()
                );
            }
            Ok(0)
        }

        Command::Bench {
            input,
            include_insane,
            overrides,
        } => {
            run_bench(&input, include_insane, overrides, as_json)?;
            Ok(0)
        }

        Command::Init {
            path,
            sprites,
            output,
            preset,
            auto,
            force,
        } => {
            if path.exists() && !force {
                bail!(
                    "'{}' already exists (pass --force to overwrite)",
                    path.display()
                );
            }
            let cwd = std::env::current_dir().context("resolve current directory")?;
            let target_dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| {
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        cwd.join(p)
                    }
                })
                .unwrap_or_else(|| cwd.clone());

            let mut proj = if auto {
                let resolved_sprites = if sprites.is_absolute() {
                    sprites.clone()
                } else {
                    let from_manifest = target_dir.join(&sprites);
                    if from_manifest.exists() {
                        from_manifest
                    } else {
                        cwd.join(&sprites)
                    }
                };
                let resolved_output = if output.is_absolute() {
                    output.clone()
                } else {
                    target_dir.join(&output)
                };
                let report = advise_directory(&resolved_sprites, resolved_output)?;
                let mut m = report.recommended_manifest.rebase_paths(&cwd, &target_dir);
                if let Some(p) = preset {
                    AtlasPreset::from(p).apply_to(&mut m);
                }
                m
            } else {
                let mut m = ProjectManifest::ad_hoc(sprites, output);
                if let Some(p) = preset {
                    AtlasPreset::from(p).apply_to(&mut m);
                }
                m
            };
            if proj.build.cache_dir.is_none() {
                proj.build.cache_dir = Some(PathBuf::from(".tex-packer-cache"));
            }
            proj.save_atomic(&path, &[])
                .with_context(|| format!("write '{}'", path.display()))?;
            if !as_json {
                println!("Created manifest at {}", path.display());
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "created": path }))?
                );
            }
            Ok(0)
        }
    }
}

fn load_manifest_with_overrides(
    manifest_path: &Path,
    overrides: OverrideArgs,
) -> Result<(ProjectManifest, PathBuf)> {
    // Parse strict TOML first, apply preset (if any) and CLI overrides, THEN validate.
    let mut proj = ProjectManifest::from_file_unvalidated(manifest_path)?;
    if let Some(preset) = overrides.preset {
        AtlasPreset::from(preset).apply_to(&mut proj);
    }
    proj.apply_overrides(&overrides.into_cli_overrides());
    proj.validate()?;
    let base_dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    Ok((proj, base_dir))
}

fn run_advise(
    input: &Path,
    output: PathBuf,
    write_path: Option<&Path>,
    force: bool,
    as_json: bool,
) -> Result<()> {
    let report = advise_directory(input, output)?;
    if let Some(manifest_path) = write_path {
        if manifest_path.exists() && !force {
            bail!(
                "'{}' already exists (pass --force to overwrite)",
                manifest_path.display()
            );
        }
        let cwd = std::env::current_dir().context("resolve current directory")?;
        let target_dir = manifest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| {
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    cwd.join(p)
                }
            })
            .unwrap_or_else(|| cwd.clone());
        let mut rebased = report.recommended_manifest.rebase_paths(&cwd, &target_dir);
        if rebased.build.cache_dir.is_none() {
            rebased.build.cache_dir = Some(PathBuf::from(".tex-packer-cache"));
        }
        rebased
            .save_atomic(manifest_path, &[])
            .with_context(|| format!("write manifest to '{}'", manifest_path.display()))?;
    }

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let m = &report.metrics;
    println!(
        "Asset Analysis ({} sprites | median {}×{} | max {}×{})",
        m.sprite_count, m.median_width, m.median_height, m.max_width, m.max_height
    );
    println!(
        "  Recommended preset: {} (`{}`)",
        report.recommended_preset.label(),
        report.recommended_preset.id()
    );
    println!(
        "  Suggested max page: {}×{} | Trim savings: {:.1}% | Duplicates: {} | Overdraw inside bounds: {:.1}%",
        m.recommended_max_dim,
        m.recommended_max_dim,
        m.trim_savings_pct,
        m.duplicate_sprites,
        m.polygon_overdraw_savings_pct
    );

    println!("\nFindings & Engine Contracts:");
    for f in &report.findings {
        let tag = match f.kind {
            FindingKind::Recommendation => "RECOMMEND",
            FindingKind::Info => "INFO     ",
            FindingKind::ContractNote => "CONTRACT ",
        };
        println!("  [{tag}] {}", f.title);
        println!("              {}", f.detail);
    }

    if let Some(manifest_path) = write_path {
        println!("\nWrote tailored manifest to {}", manifest_path.display());
    } else {
        println!(
            "\nQuick start:\n  tex-packer pack {} -o out --auto\n  tex-packer advise {} --write atlas.toml",
            input.display(),
            input.display()
        );
    }
    Ok(())
}

fn load_atlas_json(path: &Path) -> Result<Atlas> {
    load_atlas_file(path).with_context(|| format!("load atlas metadata '{}'", path.display()))
}

fn print_build_report(report: &BuildReport, as_json: bool) -> Result<()> {
    if as_json {
        let summary = BuildJsonSummary::from_report(report);
        println!("{}", serde_json::to_string_pretty(&summary)?);
        return Ok(());
    }

    let mode = if report.dry_run { "CHECK" } else { "BUILT" };
    let sprites = report.atlas.sprite_infos().len();
    let regions = report.atlas.regions().len();
    let dedup_saved = sprites.saturating_sub(regions);
    let gpu_kb = estimate_gpu_bytes(&report.atlas) as f64 / 1024.0;

    println!(
        "[{mode}] {} pages | {} sprites ({} unique, {} deduped) | {} channel(s) | est. {:.1} KiB GPU | {} ms",
        report.atlas.pages().len(),
        sprites,
        regions,
        dedup_saved,
        report.atlas.channels().len(),
        gpu_kb,
        report.elapsed_ms
    );

    if report.dry_run {
        println!(
            "  Dry-run validated {} planned file(s); zero bytes written.",
            report.planned_files.len()
        );
    } else {
        println!(
            "  Wrote {} file(s) to {} (layout cache hit: {}, pages reused: {}, re-encoded: {}, stale removed: {})",
            report.written_files.len(),
            report.output_dir.display(),
            report.cache_hit_layout,
            report.reused_pages,
            report.reencoded_pages,
            report.removed_stale_files.len()
        );
    }

    if let Some(diff) = &report.diff_from_previous
        && !diff.is_empty()
    {
        println!(
            "  Diff vs previous: +{} added, -{} removed, ~{} moved, #{} resized, ={} unchanged",
            diff.added.len(),
            diff.removed.len(),
            diff.moved.len(),
            diff.resized.len(),
            diff.unchanged
        );
    }
    Ok(())
}

fn run_watch(
    manifest_path: &Path,
    overrides: OverrideArgs,
    debounce_ms: u64,
    as_json: bool,
) -> Result<()> {
    let manifest_abs = canonicalize_clean(manifest_path);
    if !manifest_abs.is_file() {
        bail!("manifest '{}' does not exist", manifest_path.display());
    }
    let manifest_key = normalize_path_key(&manifest_abs);

    let (mut current_proj, mut base_dir) =
        load_manifest_with_overrides(&manifest_abs, overrides.clone())?;
    let resolve_out = |proj: &ProjectManifest, bd: &Path| -> PathBuf {
        if proj.output.dir.is_absolute() {
            proj.output.dir.clone()
        } else {
            bd.join(&proj.output.dir)
        }
    };
    let mut out_dir = resolve_out(&current_proj, &base_dir);
    let mut last_written_keys: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Install filesystem watches BEFORE running the initial build so an initial asset/missing-dir
    // error still recovers automatically once the user fixes or adds the missing file!
    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })
    .context("create filesystem watcher")?;

    let mut watched: std::collections::HashMap<PathBuf, RecursiveMode> =
        std::collections::HashMap::new();
    let sync_watches = |watcher: &mut notify::RecommendedWatcher,
                        watched: &mut std::collections::HashMap<PathBuf, RecursiveMode>,
                        proj: &ProjectManifest,
                        bd: &Path|
     -> Result<()> {
        let mut desired: std::collections::HashMap<PathBuf, RecursiveMode> =
            std::collections::HashMap::new();
        if let Some(parent) = manifest_abs.parent() {
            desired.insert(parent.to_path_buf(), RecursiveMode::NonRecursive);
        }
        for src in &proj.sources {
            let root = if src.root.is_absolute() {
                src.root.clone()
            } else {
                bd.join(&src.root)
            };
            let (watch_target, mode) = if root.exists() {
                let m = if src.recursive {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                };
                (root, m)
            } else if let Some(ancestor) = nearest_existing_ancestor(&root) {
                // Watch nearest existing ancestor recursively so creating the missing source root triggers recovery.
                (ancestor, RecursiveMode::Recursive)
            } else {
                continue;
            };
            desired
                .entry(watch_target)
                .and_modify(|m| {
                    if mode == RecursiveMode::Recursive {
                        *m = RecursiveMode::Recursive;
                    }
                })
                .or_insert(mode);
        }
        // Unwatch removed or mode-changed roots first.
        let stale: Vec<PathBuf> = watched
            .iter()
            .filter(|(p, m)| desired.get(*p) != Some(*m))
            .map(|(p, _)| p.clone())
            .collect();
        for p in stale {
            let _ = watcher.unwatch(&p);
            watched.remove(&p);
        }
        // Watch new or updated roots.
        for (p, mode) in desired {
            if let std::collections::hash_map::Entry::Vacant(e) = watched.entry(p) {
                watcher.watch(e.key(), mode)?;
                e.insert(mode);
            }
        }
        Ok(())
    };

    sync_watches(&mut watcher, &mut watched, &current_proj, &base_dir)?;

    let run_build_once = |proj: &ProjectManifest, bd: &Path| -> Result<(PathBuf, Vec<PathBuf>)> {
        let report = execute_build(BuildRequest {
            manifest: proj,
            base_dir: bd,
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })?;
        print_build_report(&report, as_json)?;
        Ok((report.output_dir, report.written_files))
    };

    match run_build_once(&current_proj, &base_dir) {
        Ok((od, written)) => {
            out_dir = od;
            last_written_keys = written.iter().map(|p| normalize_path_key(p)).collect();
        }
        Err(err) => {
            eprintln!("[WATCH ERROR] initial build failed (watching for fixes): {err:#}");
        }
    }

    if !as_json {
        println!(
            "Watching {} path(s) (debounce {} ms). Press Ctrl+C to stop.",
            watched.len(),
            debounce_ms
        );
    }

    let settle = Duration::from_millis(debounce_ms.max(20));
    while let Ok(event_res) = rx.recv() {
        if !is_relevant_event(
            &event_res,
            &manifest_key,
            &out_dir,
            &current_proj,
            &base_dir,
            &last_written_keys,
        ) {
            continue;
        }
        // Coalesce ONLY relevant burst events until quiet for `settle`.
        let mut deadline = Instant::now() + settle;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(remaining) {
                Ok(next_res) => {
                    if is_relevant_event(
                        &next_res,
                        &manifest_key,
                        &out_dir,
                        &current_proj,
                        &base_dir,
                        &last_written_keys,
                    ) {
                        deadline = Instant::now() + settle;
                    }
                }
                Err(_) => break,
            }
        }

        // Reload manifest and sync watches BEFORE executing build so pointing at a new source
        // directory immediately starts watching it even if its first build errors!
        match load_manifest_with_overrides(&manifest_abs, overrides.clone()) {
            Ok((proj, bd)) => {
                current_proj = proj;
                base_dir = bd;
                out_dir = resolve_out(&current_proj, &base_dir);
                if let Err(err) = sync_watches(&mut watcher, &mut watched, &current_proj, &base_dir)
                {
                    eprintln!("[WATCH WARN] failed to update watched paths: {err:#}");
                }
                match run_build_once(&current_proj, &base_dir) {
                    Ok((od, written)) => {
                        out_dir = od;
                        last_written_keys = written.iter().map(|p| normalize_path_key(p)).collect();
                    }
                    Err(err) => {
                        eprintln!("[WATCH ERROR] {err:#}");
                    }
                }
            }
            Err(err) => {
                eprintln!("[WATCH ERROR] manifest reload failed: {err:#}");
            }
        }
    }
    Ok(())
}

fn is_relevant_event(
    res: &notify::Result<notify::Event>,
    manifest_key: &str,
    out_dir: &Path,
    proj: &ProjectManifest,
    base_dir: &Path,
    last_written_keys: &std::collections::HashSet<String>,
) -> bool {
    let Ok(ev) = res else {
        return false;
    };
    if matches!(ev.kind, EventKind::Access(_)) {
        return false;
    }
    let cache_dir = proj.build.cache_dir.as_ref().map(|c| {
        if c.is_absolute() {
            c.clone()
        } else {
            base_dir.join(c)
        }
    });
    let out_overlaps_source = proj.sources.iter().any(|s| {
        let root = if s.root.is_absolute() {
            s.root.clone()
        } else {
            base_dir.join(&s.root)
        };
        path_is_within(out_dir, &root) || path_is_within(&root, out_dir)
    });
    ev.paths.iter().any(|p| {
        let pk = normalize_path_key(p);
        if pk == manifest_key {
            return true;
        }
        if let Some(name) = p.file_name().and_then(|n| n.to_str())
            && (name == ".tex-packer.lock"
                || name == ".tex-packer-tx.json"
                || name.starts_with(".tex-packer-tmp-")
                || name.starts_with(".tex-packer-bak-"))
        {
            return false;
        }
        if let Some(cc) = &cache_dir
            && path_is_within(p, cc)
        {
            return false;
        }
        !(path_is_within(p, out_dir) && (!out_overlaps_source || last_written_keys.contains(&pk)))
    })
}

fn run_inspect(path: &Path, list_sprites: bool, as_json: bool) -> Result<()> {
    let atlas = load_atlas_json(path)?;
    let stats = atlas.stats();
    let total_sprites = stats.num_sprites;
    let total_regions = stats.num_regions;
    let gpu_bytes = stats.estimated_gpu_bytes;
    let total_area = stats.page_area;
    let used_area = stats.allocation_area;
    let occupancy = stats.allocation_occupancy * 100.0;

    if as_json {
        #[derive(Serialize)]
        struct PageSummary {
            index: u32,
            width: u32,
            height: u32,
            regions: usize,
            occupancy_pct: f64,
        }
        let pages: Vec<PageSummary> = atlas
            .pages()
            .iter()
            .map(|p| {
                let pa = p.size.width() as u128 * p.size.height() as u128;
                let ua: u128 = p
                    .region_range()
                    .map(|ri| {
                        let r = atlas.regions()[ri];
                        r.allocation.w as u128 * r.allocation.h as u128
                    })
                    .sum();
                PageSummary {
                    index: p.index,
                    width: p.size.width(),
                    height: p.size.height(),
                    regions: p.region_range().len(),
                    occupancy_pct: if pa > 0 {
                        (ua as f64 / pa as f64) * 100.0
                    } else {
                        0.0
                    },
                }
            })
            .collect();
        #[derive(Serialize)]
        struct InspectSummary<'a> {
            version: &'a str,
            spacing: [u32; 4],
            mip_levels: u32,
            alpha_bleed: bool,
            premultiplied_alpha: bool,
            sprites: usize,
            unique_regions: usize,
            dedup_saved: usize,
            occupancy_pct: f64,
            estimated_gpu_bytes: u128,
            channels: Vec<String>,
            textures: &'a [tex_packer_core::ChannelTextureBinding],
            animations: usize,
            pages: Vec<PageSummary>,
        }
        let out = InspectSummary {
            version: &atlas.meta().version,
            spacing: atlas.meta().spacing,
            mip_levels: atlas.meta().mip_levels,
            alpha_bleed: atlas.meta().alpha_bleed,
            premultiplied_alpha: atlas.meta().premultiplied_alpha,
            sprites: total_sprites,
            unique_regions: total_regions,
            dedup_saved: total_sprites.saturating_sub(total_regions),
            occupancy_pct: occupancy,
            estimated_gpu_bytes: gpu_bytes,
            channels: atlas
                .channels()
                .iter()
                .map(|c| format!("{} ({:?})", c.name, c.format))
                .collect(),
            textures: atlas.textures(),
            animations: atlas.animations().len(),
            pages,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!("Atlas: {}", path.display());
    println!(
        "  Meta: tex-packer {} | spacing={:?} | mips={} | alpha_bleed={} | premul={}",
        atlas.meta().version,
        atlas.meta().spacing,
        atlas.meta().mip_levels,
        atlas.meta().alpha_bleed,
        atlas.meta().premultiplied_alpha
    );
    println!(
        "  Sprites: {} logical ({} unique physical regions, {} deduplicated)",
        total_sprites,
        total_regions,
        total_sprites.saturating_sub(total_regions)
    );
    println!(
        "  Occupancy: {:.2}% ({} / {} px) | Est. GPU: {:.1} KiB",
        occupancy,
        used_area,
        total_area,
        gpu_bytes as f64 / 1024.0
    );
    println!("  Channels:");
    for ch in atlas.channels() {
        if let Some(binding) = atlas.texture_binding(&ch.name) {
            let layout_tag = if binding.is_array { "array" } else { "2d" };
            println!(
                "    - {} ({:?}, {:?}, default={:?}) -> {} {} [{}] ({} file(s))",
                ch.name,
                ch.format,
                ch.semantic,
                ch.default_fill,
                binding.container.as_str(),
                binding.gpu_format.as_str(),
                layout_tag,
                binding.files.len()
            );
        } else {
            println!(
                "    - {} ({:?}, {:?}, default={:?})",
                ch.name, ch.format, ch.semantic, ch.default_fill
            );
        }
    }
    println!("  Pages ({}):", atlas.pages().len());
    for p in atlas.pages() {
        let pa = p.size.width() as u128 * p.size.height() as u128;
        let ua: u128 = p
            .region_range()
            .map(|ri| {
                let r = atlas.regions()[ri];
                r.allocation.w as u128 * r.allocation.h as u128
            })
            .sum();
        let occ = if pa > 0 {
            (ua as f64 / pa as f64) * 100.0
        } else {
            0.0
        };
        println!(
            "    - Page {}: {}x{} ({} regions, {:.1}% fill)",
            p.index,
            p.size.width(),
            p.size.height(),
            p.region_range().len(),
            occ
        );
    }

    if !atlas.animations().is_empty() {
        println!("  Animations ({}):", atlas.animations().len());
        for clip in atlas.animations() {
            let total_ms: u32 = clip.frames.iter().map(|f| f.duration_ms).sum();
            let same_page = atlas.animation_page_index(clip);
            println!(
                "    - {} ({} frames, {} ms, {:?}, page={:?})",
                clip.name,
                clip.frames.len(),
                total_ms,
                clip.direction,
                same_page
            );
        }
    }

    if list_sprites {
        println!("  Sprites:");
        for s in atlas.sprites() {
            println!(
                "    - {} -> page {} content=({},{},{}x{}) trimmed={} rotated={:?}",
                s.key(),
                s.region.page_index,
                s.region.content.x,
                s.region.content.y,
                s.region.content.w,
                s.region.content.h,
                s.trimmed(),
                s.region.orientation
            );
        }
    }

    Ok(())
}

fn run_bench(
    input: &Path,
    include_insane: bool,
    overrides: OverrideArgs,
    as_json: bool,
) -> Result<()> {
    let mut proj = ProjectManifest::ad_hoc(input.to_path_buf(), PathBuf::from("out"));
    if let Some(preset) = overrides.preset {
        AtlasPreset::from(preset).apply_to(&mut proj);
    }
    proj.apply_overrides(&overrides.into_cli_overrides());
    proj.validate()?;

    let cwd = std::env::current_dir().context("resolve current directory")?;
    let decode_start = Instant::now();
    let discovered = discover_sprites(&proj, &cwd)?;
    let assets = decode_sprites(
        &discovered,
        &proj.channels,
        proj.atlas.max_buffer_bytes,
        None,
    )?;
    let decode_ms = decode_start.elapsed().as_secs_f64() * 1000.0;

    let inputs = assets.as_sprite_inputs();
    let base_opts = proj.to_core_options()?;

    let mut tiers: Vec<(&'static str, Search)> = vec![
        ("fast", Search::Fast),
        ("balanced", Search::Balanced),
        ("thorough", Search::Thorough),
    ];
    if include_insane {
        tiers.push((
            "insane",
            Search::Insane {
                iterations: proj.atlas.insane_iterations,
                seed: proj.atlas.insane_seed,
            },
        ));
    }

    #[derive(Serialize)]
    struct BenchRow {
        tier: &'static str,
        pages: usize,
        total_area_px: u128,
        occupancy_pct: f64,
        estimated_gpu_bytes: u128,
        prepare_ms: f64,
        layout_ms: f64,
    }

    let mut rows = Vec::with_capacity(tiers.len());
    for (name, search) in tiers {
        let mut opts = base_opts.clone();
        opts.search = search;

        let t0 = Instant::now();
        let prepared = Atlas::prepare(&inputs, &opts)?;
        let prepare_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let atlas = prepared.layout()?;
        let layout_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let st = atlas.stats();
        rows.push(BenchRow {
            tier: name,
            pages: st.num_pages,
            total_area_px: st.page_area,
            occupancy_pct: st.allocation_occupancy * 100.0,
            estimated_gpu_bytes: st.estimated_gpu_bytes,
            prepare_ms,
            layout_ms,
        });
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "sprites": assets.sprites.len(),
                "decode_ms": decode_ms,
                "results": rows,
            }))?
        );
    } else {
        println!(
            "Benchmark ({} sprites decoded in {:.2} ms, excluded from layout timings):",
            assets.sprites.len(),
            decode_ms
        );
        println!(
            "{:<10} {:>6} {:>12} {:>10} {:>12} {:>10}",
            "Tier", "Pages", "Area (px)", "Fill (%)", "Prepare ms", "Layout ms"
        );
        for r in &rows {
            println!(
                "{:<10} {:>6} {:>12} {:>9.2}% {:>12.2} {:>10.2}",
                r.tier, r.pages, r.total_area_px, r.occupancy_pct, r.prepare_ms, r.layout_ms
            );
        }
    }

    Ok(())
}
