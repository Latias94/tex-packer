use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tex_packer_core::{
    AlphaMode, ChannelSemantic, ChannelSpec, DuplicateKeys, EmptySpritePolicy, Extent, GutterMode,
    NormalRotation, Objective, Options, PageConstraint, PageShape, PixelFormat, PolygonOptions,
    RotationPolicy, SamplingOptions, Search, Spacing, TrimMode,
};

use crate::error::{PipelineError, Result};

/// Declarative `atlas.toml` project manifest (schema version 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectManifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default)]
    pub atlas: AtlasSection,
    #[serde(default)]
    pub sources: Vec<SourceSection>,
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
    /// Ordered per-sprite glob rules injecting `pivot`, `nine_slice`, `allow_rotation`, or `page_group`.
    #[serde(default)]
    pub sprite_rules: Vec<SpriteRule>,
    #[serde(default)]
    pub sampling: SamplingSection,
    #[serde(default)]
    pub output: OutputSection,
    #[serde(default)]
    pub build: BuildSection,
}

fn default_manifest_version() -> u32 {
    1
}

impl Default for ProjectManifest {
    fn default() -> Self {
        Self {
            version: 1,
            atlas: AtlasSection::default(),
            sources: Vec::new(),
            channels: Vec::new(),
            sprite_rules: Vec::new(),
            sampling: SamplingSection::default(),
            output: OutputSection::default(),
            build: BuildSection::default(),
        }
    }
}

impl ProjectManifest {
    /// Constructs a clean ad-hoc manifest for a single directory (used by CLI `pack` & GUI folder mode).
    pub fn ad_hoc(input_dir: PathBuf, output_dir: PathBuf) -> Self {
        Self {
            version: 1,
            atlas: AtlasSection::default(),
            sources: vec![SourceSection {
                root: input_dir,
                ..SourceSection::default()
            }],
            channels: Vec::new(),
            sprite_rules: Vec::new(),
            sampling: SamplingSection::default(),
            output: OutputSection {
                dir: output_dir,
                ..OutputSection::default()
            },
            build: BuildSection::default(),
        }
    }

    /// Parses strict `atlas.toml` text (rejecting unknown fields) without running semantic validation yet.
    /// Useful when CLI overrides will be applied before final validation.
    pub fn from_toml_str_unvalidated(toml_str: &str, path_for_err: &Path) -> Result<Self> {
        toml::from_str(toml_str).map_err(|err| PipelineError::ManifestParse {
            path: path_for_err.to_path_buf(),
            reason: err.to_string(),
        })
    }

    /// Parses strict `atlas.toml` text, rejecting unknown fields and validating all constraints.
    pub fn from_toml_str(toml_str: &str, path_for_err: &Path) -> Result<Self> {
        let manifest = Self::from_toml_str_unvalidated(toml_str, path_for_err)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Reads an `atlas.toml` file from disk without semantic validation (for CLI override merging).
    pub fn from_file_unvalidated(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|source| PipelineError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str_unvalidated(&content, path)
    }

    /// Reads and validates an `atlas.toml` file from disk.
    pub fn from_file(path: &Path) -> Result<Self> {
        let manifest = Self::from_file_unvalidated(path)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Returns a copy whose relative `sources[*].root`, `output.dir`, and `build.cache_dir`
    /// paths are rebased from `from_base` to `to_base` (preserving exact target locations when
    /// saving a manifest into a different directory).
    pub fn rebase_paths(&self, from_base: &Path, to_base: &Path) -> Self {
        let mut cloned = self.clone();
        let rebase = |p: &Path| -> PathBuf {
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                from_base.join(p)
            };
            let abs_norm = std::fs::canonicalize(&abs).unwrap_or(abs);
            let to_norm = std::fs::canonicalize(to_base).unwrap_or_else(|_| to_base.to_path_buf());
            relative_path_from(&abs_norm, &to_norm).unwrap_or(abs_norm)
        };
        for src in &mut cloned.sources {
            src.root = rebase(&src.root);
        }
        cloned.output.dir = rebase(&cloned.output.dir);
        if let Some(ref c) = cloned.build.cache_dir {
            cloned.build.cache_dir = Some(rebase(c));
        }
        cloned
    }

    /// Serializes this manifest to human-readable TOML.
    pub fn to_toml_pretty(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|err| PipelineError::InvalidManifest {
            reason: err.to_string(),
        })
    }

    /// Applies explicit CLI flag overrides on top of TOML values (CLI always wins).
    pub fn apply_overrides(&mut self, overrides: &CliOverrides) {
        if let Some(ref name) = overrides.name {
            self.atlas.name = name.clone();
        }
        if let Some(w) = overrides.max_width {
            self.atlas.max_width = w;
        }
        if let Some(h) = overrides.max_height {
            self.atlas.max_height = h;
        }
        if let Some(fixed) = overrides.fixed_size {
            self.atlas.fixed_size = fixed;
        }
        if let Some(shape) = overrides.shape {
            self.atlas.shape = shape;
        }
        if let Some(m) = overrides.multiple_of {
            self.atlas.multiple_of = Some(m);
        }
        if let Some(border) = overrides.border {
            self.atlas.border = border;
        }
        if let Some(gap) = overrides.gap {
            self.atlas.gap = gap;
        }
        if let Some(extrude) = overrides.extrude {
            self.atlas.extrude = extrude;
        }
        if let Some(align) = overrides.align {
            self.atlas.align = align;
        }
        if let Some(allow_rotation) = overrides.allow_rotation {
            self.atlas.allow_rotation = allow_rotation;
        }
        if let Some(trim) = overrides.trim {
            self.atlas.trim = trim;
        }
        if let Some(threshold) = overrides.trim_threshold {
            self.atlas.trim_threshold = threshold;
        }
        if let Some(dedup) = overrides.deduplicate {
            self.atlas.deduplicate = dedup;
        }
        if let Some(search) = overrides.search {
            self.atlas.search = search;
        }
        if let Some(objective) = overrides.objective {
            self.atlas.objective = objective;
        }
        if let Some(max_pages) = overrides.max_pages {
            self.atlas.max_pages = Some(max_pages);
        }
        if let Some(extract_polygons) = overrides.extract_polygons {
            self.atlas.extract_polygons = extract_polygons;
        }
        if let Some(inflate) = overrides.polygon_inflate {
            self.atlas.polygon_inflate = inflate;
        }
        if let Some(mip_levels) = overrides.mip_levels {
            self.sampling.mip_levels = mip_levels;
        }
        if let Some(alpha_bleed) = overrides.alpha_bleed {
            self.sampling.alpha_bleed = alpha_bleed;
        }
        if let Some(bleed_threshold) = overrides.bleed_threshold {
            self.sampling.bleed_threshold = Some(bleed_threshold);
        }
        if let Some(mask_secondary) = overrides.mask_secondary_channels {
            self.sampling.mask_secondary_channels = mask_secondary;
        }
        if let Some(premul) = overrides.premultiplied_alpha {
            self.sampling.premultiplied_alpha = premul;
        }
        if let Some(block_align) = overrides.block_align {
            self.sampling.block_align = Some(block_align);
        }
        if let Some(ref output_dir) = overrides.output_dir {
            self.output.dir = output_dir.clone();
        }
        if let Some(texture) = overrides.texture {
            self.output.texture = texture;
            if texture != TextureFormat::Ktx2 {
                if overrides.texture_array.is_none() {
                    self.output.texture_array = false;
                }
                if overrides.compression.is_none() {
                    self.output.compression = GpuCompression::None;
                }
            }
        }
        if let Some(texture_array) = overrides.texture_array {
            self.output.texture_array = texture_array;
        }
        if let Some(compression) = overrides.compression {
            self.output.compression = compression;
        }
        if let Some(effort) = overrides.compression_effort {
            self.output.compression_effort = effort;
        }
        if let Some(ref metadata) = overrides.metadata {
            self.output.metadata = metadata.clone();
        }
        if let Some(mode) = overrides.build_mode {
            self.build.mode = mode;
        }
        if let Some(ref cache_dir) = overrides.cache_dir {
            self.build.cache_dir = Some(cache_dir.clone());
        }
        if let Some(key_mode) = overrides.key_mode {
            for src in &mut self.sources {
                src.key_mode = key_mode;
            }
        }
        if let Some(pg_mode) = overrides.page_group_mode {
            for src in &mut self.sources {
                src.page_group_mode = pg_mode;
            }
        }
        if let Some(recursive) = overrides.recursive {
            for src in &mut self.sources {
                src.recursive = recursive;
            }
        }
    }

    /// Validates all manifest fields and invariants.
    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(PipelineError::InvalidManifest {
                reason: format!("unsupported manifest version {}, expected 1", self.version),
            });
        }
        if self.atlas.name.trim().is_empty() {
            return Err(PipelineError::InvalidManifest {
                reason: "atlas.name must not be empty".into(),
            });
        }
        if self.atlas.name.contains(['/', '\\']) || self.atlas.name.contains("..") {
            return Err(PipelineError::InvalidManifest {
                reason: format!(
                    "atlas.name '{}' must be a simple base name without path separators",
                    self.atlas.name
                ),
            });
        }
        if self.atlas.max_width == 0 || self.atlas.max_height == 0 {
            return Err(PipelineError::InvalidManifest {
                reason: "atlas.max_width and atlas.max_height must be positive".into(),
            });
        }
        if self.atlas.align == 0 {
            return Err(PipelineError::InvalidManifest {
                reason: "atlas.align must be >= 1".into(),
            });
        }
        if self.atlas.shape == PageShapeKind::MultipleOf
            && self.atlas.multiple_of.is_none_or(|m| m == 0)
        {
            return Err(PipelineError::InvalidManifest {
                reason: "atlas.multiple_of must be >= 1 when shape = \"multiple-of\"".into(),
            });
        }
        if self.sampling.mip_levels == 0 || self.sampling.mip_levels > 16 {
            return Err(PipelineError::InvalidManifest {
                reason: format!(
                    "sampling.mip_levels must be in 1..=16, got {}",
                    self.sampling.mip_levels
                ),
            });
        }
        if self.sampling.block_align == Some(0) {
            return Err(PipelineError::InvalidManifest {
                reason: "sampling.block_align must be >= 1 when set".into(),
            });
        }
        if !self.atlas.polygon_inflate.is_finite() || self.atlas.polygon_inflate < 0.0 {
            return Err(PipelineError::InvalidManifest {
                reason: "atlas.polygon_inflate must be a finite non-negative number".into(),
            });
        }
        if self.sources.is_empty() {
            return Err(PipelineError::InvalidManifest {
                reason: "manifest must configure at least one [[sources]] entry".into(),
            });
        }
        if self.output.metadata.is_empty() {
            return Err(PipelineError::InvalidManifest {
                reason: "output.metadata must specify at least one metadata format".into(),
            });
        }
        if self.output.texture_array {
            if self.output.texture != TextureFormat::Ktx2 {
                return Err(PipelineError::InvalidManifest {
                    reason: "output.texture_array = true requires output.texture = \"ktx2\"".into(),
                });
            }
            if !self.atlas.fixed_size {
                return Err(PipelineError::InvalidManifest {
                    reason: "output.texture_array = true requires atlas.fixed_size = true so all array layers share identical dimensions and UV coordinates".into(),
                });
            }
            if matches!(
                self.output.compression,
                GpuCompression::Uastc | GpuCompression::Astc4x4
            ) {
                return Err(PipelineError::InvalidManifest {
                    reason: "output.texture_array = true does not support external toktx UASTC/ASTC4x4 compression; use `auto`, `bc7`, `bc5`, `bc4`, `bc6h`, or `none`".into(),
                });
            }
            if self
                .output
                .metadata
                .iter()
                .any(|m| matches!(m, MetadataFormat::TpHash | MetadataFormat::TpArray))
            {
                return Err(PipelineError::InvalidManifest {
                    reason: "output.texture_array = true cannot export legacy TexturePacker tp-hash/tp-array JSON (no array_layer field); use `native`, `binary`, or `rust`".into(),
                });
            }
        }
        if self.output.compression != GpuCompression::None
            && self.output.texture != TextureFormat::Ktx2
        {
            return Err(PipelineError::InvalidManifest {
                reason: "output.compression requires output.texture = \"ktx2\"".into(),
            });
        }
        for (s_idx, src) in self.sources.iter().enumerate() {
            if let Some(ref grid) = src.grid {
                if grid.tile_width == 0 || grid.tile_height == 0 {
                    return Err(PipelineError::InvalidManifest {
                        reason: format!(
                            "sources[{s_idx}].grid tile_width and tile_height must be positive"
                        ),
                    });
                }
                if grid.animation_fps == Some(0) {
                    return Err(PipelineError::InvalidManifest {
                        reason: format!(
                            "sources[{s_idx}].grid animation_fps must be >= 1 when set"
                        ),
                    });
                }
            }
        }
        for (r_idx, rule) in self.sprite_rules.iter().enumerate() {
            if rule.pattern.trim().is_empty() {
                return Err(PipelineError::InvalidManifest {
                    reason: format!("sprite_rules[{r_idx}].match must not be empty"),
                });
            }
            if let Some(p) = rule.pivot
                && (!p[0].is_finite() || !p[1].is_finite())
            {
                return Err(PipelineError::InvalidManifest {
                    reason: format!("sprite_rules[{r_idx}].pivot must be finite"),
                });
            }
        }

        let mut names = HashSet::new();
        let mut suffixes = HashSet::new();
        let default_channels = [ChannelConfig::default()];
        let channels_to_check: &[ChannelConfig] = if self.channels.is_empty() {
            &default_channels
        } else {
            &self.channels
        };
        for (idx, ch) in channels_to_check.iter().enumerate() {
            if ch.name.contains(['/', '\\']) || ch.name.contains("..") {
                return Err(PipelineError::InvalidManifest {
                    reason: format!("channel '{}' requires a simple output name", ch.name),
                });
            }
            if ch.name.trim().is_empty() {
                return Err(PipelineError::InvalidManifest {
                    reason: "channel name must not be empty".into(),
                });
            }
            if ch.semantic.is_normal()
                && matches!(ch.format, PixelFormatKind::R8 | PixelFormatKind::R16)
            {
                return Err(PipelineError::InvalidManifest {
                    reason: format!(
                        "channel '{}' cannot use single-channel {:?} for normal semantic",
                        ch.name, ch.format
                    ),
                });
            }
            if ch.format == PixelFormatKind::Rgba16f && self.output.texture != TextureFormat::Ktx2 {
                return Err(PipelineError::InvalidManifest {
                    reason: format!(
                        "channel '{}' uses HDR format rgba16f which requires output.texture = \"ktx2\" (PNG/WebP clamp or quantize HDR energy)",
                        ch.name
                    ),
                });
            }
            if matches!(ch.format, PixelFormatKind::R16 | PixelFormatKind::Rgba16)
                && self.output.texture == TextureFormat::Webp
            {
                return Err(PipelineError::InvalidManifest {
                    reason: format!(
                        "channel '{}' uses 16-bit format {:?} which cannot be stored losslessly in 8-bit WebP (use \"png\" or \"ktx2\")",
                        ch.name, ch.format
                    ),
                });
            }
            if let Err(msg) =
                validate_channel_compression(ch.format, ch.semantic, self.output.compression)
            {
                return Err(PipelineError::InvalidManifest {
                    reason: format!("channel '{}': {msg}", ch.name),
                });
            }
            if !names.insert(ch.name.as_str()) {
                return Err(PipelineError::InvalidManifest {
                    reason: format!("duplicate channel name '{}'", ch.name),
                });
            }
            if idx == 0 && ch.suffix.as_deref().is_some_and(|s| !s.is_empty()) {
                return Err(PipelineError::InvalidManifest {
                    reason: format!(
                        "primary channel '{}' must not specify a filename suffix",
                        ch.name
                    ),
                });
            }
            if idx > 0 {
                let Some(suffix) = ch.suffix.as_deref().filter(|s| !s.is_empty()) else {
                    return Err(PipelineError::InvalidManifest {
                        reason: format!(
                            "secondary channel '{}' must specify a non-empty filename suffix (e.g. \"_n\")",
                            ch.name
                        ),
                    });
                };
                if !suffixes.insert(suffix) {
                    return Err(PipelineError::InvalidManifest {
                        reason: format!("duplicate channel suffix '{suffix}'"),
                    });
                }
            }
        }

        // Validate derived core options (catches PageConstraint / Spacing overflow early).
        let opts = self.to_core_options()?;
        opts.page.max_valid_size()?;
        opts.sampling.effective_spacing(opts.spacing)?;

        Ok(())
    }

    /// Returns the effective alpha-bleed threshold (`sampling.bleed_threshold`, or
    /// `atlas.trim_threshold` when `atlas.trim` is enabled, otherwise `0`).
    #[inline]
    pub fn effective_bleed_threshold(&self) -> u8 {
        self.sampling.bleed_threshold.unwrap_or(if self.atlas.trim {
            self.atlas.trim_threshold
        } else {
            0
        })
    }

    /// Returns `true` if `format` can losslessly store all configured channel precisions.
    pub fn can_use_texture_format(&self, format: TextureFormat) -> bool {
        match format {
            TextureFormat::Ktx2 => true,
            TextureFormat::Png => !self
                .channels
                .iter()
                .any(|c| c.format == PixelFormatKind::Rgba16f),
            TextureFormat::Webp => !self.channels.iter().any(|c| {
                matches!(
                    c.format,
                    PixelFormatKind::R16 | PixelFormatKind::Rgba16 | PixelFormatKind::Rgba16f
                )
            }),
        }
    }

    /// Returns `true` if `compression` is compatible with the current output format, array mode,
    /// and configured channel semantics/precisions.
    pub fn can_use_compression(&self, compression: GpuCompression) -> bool {
        if compression == GpuCompression::None {
            return true;
        }
        if self.output.texture != TextureFormat::Ktx2 {
            return false;
        }
        if self.output.texture_array
            && matches!(compression, GpuCompression::Uastc | GpuCompression::Astc4x4)
        {
            return false;
        }
        let default_channels = [ChannelConfig::default()];
        let channels = if self.channels.is_empty() {
            &default_channels[..]
        } else {
            &self.channels[..]
        };
        channels
            .iter()
            .all(|c| validate_channel_compression(c.format, c.semantic, compression).is_ok())
    }

    /// Returns `true` if `format` is compatible with the current output layout mode.
    #[inline]
    pub fn can_use_metadata(&self, format: MetadataFormat) -> bool {
        !(self.output.texture_array
            && matches!(format, MetadataFormat::TpHash | MetadataFormat::TpArray))
    }

    /// Reconciles coupled output/shape/precision constraints in place (shared by presets, GUI,
    /// and CLI workflows so switching formats or presets never leaves an invalid manifest).
    pub fn normalize_output_constraints(&mut self) {
        if self.atlas.shape == PageShapeKind::MultipleOf && self.atlas.multiple_of.is_none() {
            self.atlas.multiple_of = Some(4);
        }
        if !self.can_use_texture_format(self.output.texture) {
            self.output.texture = TextureFormat::Ktx2;
        }
        if self.output.texture != TextureFormat::Ktx2 {
            self.output.texture_array = false;
            self.output.compression = GpuCompression::None;
        }
        if self.output.texture_array {
            self.atlas.fixed_size = true;
            self.output
                .metadata
                .retain(|m| !matches!(m, MetadataFormat::TpHash | MetadataFormat::TpArray));
            if self.output.metadata.is_empty() {
                self.output.metadata.push(MetadataFormat::Native);
            }
        }
        if !self.can_use_compression(self.output.compression) {
            self.output.compression = if self.output.texture == TextureFormat::Ktx2 {
                GpuCompression::Auto
            } else {
                GpuCompression::None
            };
        }
    }

    /// Returns resolved [`ChannelSpec`] list (defaults to single RGBA8 sRGB `albedo`).
    pub fn resolved_channels(&self) -> Vec<ChannelSpec> {
        if self.channels.is_empty() {
            vec![ChannelSpec::albedo()]
        } else {
            self.channels.iter().map(ChannelConfig::to_spec).collect()
        }
    }

    /// Converts this manifest into `tex_packer_core::Options`.
    pub fn to_core_options(&self) -> Result<Options> {
        let limit = Extent::new(self.atlas.max_width, self.atlas.max_height)?;
        let shape = match self.atlas.shape {
            PageShapeKind::Free => PageShape::Free,
            PageShapeKind::PowerOfTwo => PageShape::PowerOfTwo,
            PageShapeKind::Square => PageShape::Square,
            PageShapeKind::PowerOfTwoSquare => PageShape::PowerOfTwoSquare,
            PageShapeKind::MultipleOf => PageShape::MultipleOf(self.atlas.multiple_of.unwrap_or(4)),
        };
        let page = PageConstraint {
            limit,
            fixed: self.atlas.fixed_size,
            shape,
        };

        let spacing = Spacing {
            border: self.atlas.border,
            gap: self.atlas.gap,
            extrude: self.atlas.extrude,
            align: self.atlas.align,
        };

        let rotation = if self.atlas.allow_rotation {
            RotationPolicy::Allowed
        } else {
            RotationPolicy::Disallowed
        };

        let channels = self.resolved_channels();
        let total_bpp: u32 = channels
            .iter()
            .map(|c| c.format.bytes_per_pixel() as u32)
            .sum::<u32>()
            .max(1);

        let objective = match self.atlas.objective {
            ObjectiveKind::MinimizePages => Objective::MinimizePages,
            ObjectiveKind::MinimizeArea => Objective::MinimizeArea,
            ObjectiveKind::MinimizeGpuBytes => Objective::MinimizeGpuBytes {
                bytes_per_pixel: total_bpp,
            },
        };

        let search = match self.atlas.search {
            SearchTier::Fast => Search::Fast,
            SearchTier::Balanced => Search::Balanced,
            SearchTier::Thorough => Search::Thorough,
            SearchTier::Insane => Search::Insane {
                iterations: self.atlas.insane_iterations,
                seed: self.atlas.insane_seed,
            },
        };

        let trim = if self.atlas.trim {
            let empty = match self.atlas.empty_sprite {
                EmptySpriteKind::TransparentPixel => EmptySpritePolicy::TransparentPixel,
                EmptySpriteKind::Keep => EmptySpritePolicy::Keep,
                EmptySpriteKind::Skip => EmptySpritePolicy::Skip,
            };
            TrimMode::Alpha {
                threshold: self.atlas.trim_threshold,
                empty,
            }
        } else {
            TrimMode::None
        };

        let sampling = SamplingOptions {
            mip_levels: self.sampling.mip_levels,
            alpha_bleed: self.sampling.alpha_bleed,
            bleed_threshold: self.sampling.bleed_threshold,
            mask_secondary_channels: self.sampling.mask_secondary_channels,
            alpha_mode: if self.sampling.premultiplied_alpha {
                AlphaMode::Premultiplied
            } else {
                AlphaMode::Straight
            },
            block_align: self.sampling.block_align.unwrap_or(1),
            gutter_mode: match self.sampling.gutter_mode {
                GutterModeKind::Clamp => GutterMode::ClampEdge,
                GutterModeKind::Transparent => GutterMode::Transparent,
                GutterModeKind::Mirror => GutterMode::Mirror,
            },
        };

        let extract_polygons = if self.atlas.extract_polygons {
            Some(PolygonOptions {
                alpha_threshold: self.atlas.trim_threshold,
                max_vertices: self.atlas.polygon_max_vertices.max(3) as usize,
                inflate_px: self.atlas.polygon_inflate,
            })
        } else {
            None
        };

        Ok(Options {
            page,
            spacing,
            rotation,
            objective,
            search,
            max_pages: self.atlas.max_pages,
            trim,
            deduplicate: self.atlas.deduplicate,
            duplicate_keys: DuplicateKeys::Error,
            channels,
            sampling,
            extract_polygons,
            max_buffer_bytes: self.atlas.max_buffer_bytes,
        })
    }

    /// Computes a deterministic BLAKE3 hash of every layout & rendering option (excluding source paths / output dir).
    pub fn layout_options_hash(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"tex-packer-layout-opts-v3\0");
        if let Ok(json) = serde_json::to_vec(&(
            &self.atlas,
            &self.channels,
            &self.sprite_rules,
            &self.sampling,
        )) {
            hasher.update(&json);
        }
        *hasher.finalize().as_bytes()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AtlasSection {
    #[serde(default = "default_atlas_name")]
    pub name: String,
    #[serde(default = "default_max_dim")]
    pub max_width: u32,
    #[serde(default = "default_max_dim")]
    pub max_height: u32,
    #[serde(default)]
    pub fixed_size: bool,
    #[serde(default)]
    pub shape: PageShapeKind,
    #[serde(default)]
    pub multiple_of: Option<u32>,
    #[serde(default)]
    pub border: u32,
    #[serde(default = "default_gap")]
    pub gap: u32,
    #[serde(default)]
    pub extrude: u32,
    #[serde(default = "default_align")]
    pub align: u32,
    #[serde(default = "default_true")]
    pub allow_rotation: bool,
    #[serde(default = "default_true")]
    pub trim: bool,
    #[serde(default)]
    pub trim_threshold: u8,
    #[serde(default)]
    pub empty_sprite: EmptySpriteKind,
    #[serde(default = "default_true")]
    pub deduplicate: bool,
    #[serde(default)]
    pub search: SearchTier,
    #[serde(default = "default_insane_iterations")]
    pub insane_iterations: u32,
    #[serde(default = "default_insane_seed")]
    pub insane_seed: u64,
    #[serde(default)]
    pub objective: ObjectiveKind,
    #[serde(default)]
    pub max_pages: Option<u32>,
    #[serde(default)]
    pub extract_polygons: bool,
    #[serde(default = "default_polygon_max_vertices")]
    pub polygon_max_vertices: u32,
    #[serde(default)]
    pub polygon_inflate: f32,
    #[serde(default = "default_max_buffer_bytes")]
    pub max_buffer_bytes: usize,
}

impl Default for AtlasSection {
    fn default() -> Self {
        Self {
            name: default_atlas_name(),
            max_width: default_max_dim(),
            max_height: default_max_dim(),
            fixed_size: false,
            shape: PageShapeKind::Free,
            multiple_of: None,
            border: 0,
            gap: default_gap(),
            extrude: 0,
            align: default_align(),
            allow_rotation: true,
            trim: true,
            trim_threshold: 0,
            empty_sprite: EmptySpriteKind::TransparentPixel,
            deduplicate: true,
            search: SearchTier::Balanced,
            insane_iterations: default_insane_iterations(),
            insane_seed: default_insane_seed(),
            objective: ObjectiveKind::MinimizePages,
            max_pages: None,
            extract_polygons: false,
            polygon_max_vertices: default_polygon_max_vertices(),
            polygon_inflate: 0.0,
            max_buffer_bytes: default_max_buffer_bytes(),
        }
    }
}

/// Uniform grid slicing configuration for sprite sheets inside a `[[sources]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GridSliceConfig {
    pub tile_width: u32,
    pub tile_height: u32,
    #[serde(default)]
    pub margin: u32,
    #[serde(default)]
    pub spacing: u32,
    /// Skip completely transparent grid cells (default `true`).
    #[serde(default = "default_true")]
    pub skip_empty: bool,
    /// Optional FPS emitting an [`tex_packer_core::AnimationClip`] across non-empty cells.
    #[serde(default)]
    pub animation_fps: Option<u32>,
}

/// Ordered per-sprite glob rule attaching `pivot`, `nine_slice`, `allow_rotation`, or `page_group`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpriteRule {
    #[serde(rename = "match")]
    pub pattern: String,
    #[serde(default)]
    pub pivot: Option<[f32; 2]>,
    #[serde(default)]
    pub nine_slice: Option<[u32; 4]>,
    #[serde(default)]
    pub allow_rotation: Option<bool>,
    #[serde(default)]
    pub page_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSection {
    pub root: PathBuf,
    #[serde(default = "default_include_globs")]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub key_mode: KeyMode,
    #[serde(default)]
    pub key_prefix: Option<String>,
    #[serde(default = "default_true")]
    pub recursive: bool,
    /// Optional automatic co-page grouping (`auto` keeps animations/grid sheets together by default,
    /// `none` disables all automatic grouping, `parent-dir`/`top-dir`/`source` group by folder).
    #[serde(default)]
    pub page_group_mode: PageGroupMode,
    /// Optional explicit override controlling whether multi-frame Aseprite / grid sheets are
    /// automatically grouped onto one page (defaults to `true` unless `page_group_mode = "none"`).
    #[serde(default)]
    pub group_animations: Option<bool>,
    /// Automatically parse and strip 1px black guide borders on `*.9.png` files (default `true`).
    #[serde(default = "default_true")]
    pub parse_nine_patch: bool,
    /// Optional uniform grid slicing for sprite sheets under this source.
    #[serde(default)]
    pub grid: Option<GridSliceConfig>,
}

impl SourceSection {
    /// Returns whether multi-frame Aseprite or grid sprite sheets under this source should be
    /// automatically placed in one co-page group when no explicit rule/sidecar/folder group is set.
    #[inline]
    pub fn should_group_animations(&self) -> bool {
        self.group_animations
            .unwrap_or(!matches!(self.page_group_mode, PageGroupMode::None))
    }
}

impl Default for SourceSection {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            include: default_include_globs(),
            exclude: Vec::new(),
            key_mode: KeyMode::RelativeStem,
            key_prefix: None,
            recursive: true,
            page_group_mode: PageGroupMode::Auto,
            group_animations: None,
            parse_nine_patch: true,
            grid: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelConfig {
    pub name: String,
    #[serde(default)]
    pub semantic: ChannelSemanticKind,
    #[serde(default)]
    pub format: PixelFormatKind,
    #[serde(default)]
    pub suffix: Option<String>,
    #[serde(default)]
    pub default_fill: Option<[u8; 4]>,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            name: "albedo".into(),
            semantic: ChannelSemanticKind::Albedo,
            format: PixelFormatKind::Rgba8,
            suffix: None,
            default_fill: None,
        }
    }
}

impl ChannelConfig {
    pub fn to_spec(&self) -> ChannelSpec {
        let semantic = match self.semantic {
            ChannelSemanticKind::Albedo | ChannelSemanticKind::Emissive => {
                ChannelSemantic::ColorSrgb
            }
            ChannelSemanticKind::Normal => ChannelSemantic::TangentNormal {
                rotation: NormalRotation::Disallow,
            },
            ChannelSemanticKind::NormalDirectX => ChannelSemantic::TangentNormal {
                rotation: NormalRotation::SwizzleDirectX,
            },
            ChannelSemanticKind::NormalOpenGl => ChannelSemantic::TangentNormal {
                rotation: NormalRotation::SwizzleOpenGl,
            },
            ChannelSemanticKind::NormalPreserve => ChannelSemantic::TangentNormal {
                rotation: NormalRotation::Preserve,
            },
            ChannelSemanticKind::LinearData | ChannelSemanticKind::Mask => {
                ChannelSemantic::LinearData
            }
        };
        let format = match self.format {
            PixelFormatKind::Rgba8 => PixelFormat::Rgba8,
            PixelFormatKind::Rgb8 => PixelFormat::Rgb8,
            PixelFormatKind::Rg8 => PixelFormat::Rg8,
            PixelFormatKind::R8 => PixelFormat::R8,
            PixelFormatKind::R16 => PixelFormat::R16,
            PixelFormatKind::Rgba16 => PixelFormat::Rgba16,
            PixelFormatKind::Rgba16f => PixelFormat::Rgba16F,
        };
        let semantic = if format == PixelFormat::Rgba16F && semantic == ChannelSemantic::ColorSrgb {
            ChannelSemantic::LinearData
        } else {
            semantic
        };
        let default_fill = self.default_fill.unwrap_or(match self.semantic {
            ChannelSemanticKind::Normal
            | ChannelSemanticKind::NormalDirectX
            | ChannelSemanticKind::NormalOpenGl
            | ChannelSemanticKind::NormalPreserve => [128, 128, 255, 255],
            ChannelSemanticKind::Emissive | ChannelSemanticKind::LinearData => [0, 0, 0, 255],
            ChannelSemanticKind::Albedo | ChannelSemanticKind::Mask => [0, 0, 0, 0],
        });
        ChannelSpec {
            name: self.name.clone(),
            format,
            semantic,
            default_fill,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingSection {
    #[serde(default = "default_mip_levels")]
    pub mip_levels: u32,
    #[serde(default)]
    pub alpha_bleed: bool,
    #[serde(default)]
    pub bleed_threshold: Option<u8>,
    #[serde(default = "default_true")]
    pub mask_secondary_channels: bool,
    #[serde(default)]
    pub premultiplied_alpha: bool,
    #[serde(default)]
    pub block_align: Option<u32>,
    #[serde(default)]
    pub gutter_mode: GutterModeKind,
}

impl Default for SamplingSection {
    fn default() -> Self {
        Self {
            mip_levels: 1,
            alpha_bleed: false,
            bleed_threshold: None,
            mask_secondary_channels: true,
            premultiplied_alpha: false,
            block_align: None,
            gutter_mode: GutterModeKind::Clamp,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSection {
    #[serde(default = "default_output_dir")]
    pub dir: PathBuf,
    #[serde(default)]
    pub texture: TextureFormat,
    /// Pack all pages of a channel into one single-file KTX2 `Texture2DArray` (`layerCount = pages`).
    /// Requires `texture = "ktx2"` and `atlas.fixed_size = true`.
    #[serde(default)]
    pub texture_array: bool,
    /// Optional GPU block compression for KTX2 outputs (`none`, `auto`, `bc4`, `bc5`, `bc6h`, `bc7`, `uastc`, `astc4x4`).
    #[serde(default)]
    pub compression: GpuCompression,
    /// Quality/speed tradeoff for pure-Rust BCn compression (`fast`, `balanced`, `quality`).
    #[serde(default)]
    pub compression_effort: CompressionEffort,
    #[serde(default = "default_metadata_formats")]
    pub metadata: Vec<MetadataFormat>,
    #[serde(default)]
    pub png_compression: PngCompression,
    #[serde(default = "default_true")]
    pub clean_stale: bool,
}

impl Default for OutputSection {
    fn default() -> Self {
        Self {
            dir: default_output_dir(),
            texture: TextureFormat::Png,
            texture_array: false,
            compression: GpuCompression::None,
            compression_effort: CompressionEffort::Balanced,
            metadata: default_metadata_formats(),
            png_compression: PngCompression::Default,
            clean_stale: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSection {
    #[serde(default)]
    pub mode: BuildMode,
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PageShapeKind {
    #[default]
    Free,
    PowerOfTwo,
    Square,
    PowerOfTwoSquare,
    MultipleOf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EmptySpriteKind {
    #[default]
    TransparentPixel,
    Keep,
    Skip,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SearchTier {
    Fast,
    #[default]
    Balanced,
    Thorough,
    Insane,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObjectiveKind {
    #[default]
    MinimizePages,
    MinimizeArea,
    MinimizeGpuBytes,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyMode {
    /// Relative path without extension (e.g. `ui/icons/play`).
    #[default]
    RelativeStem,
    /// Relative path with extension (e.g. `ui/icons/play.png`).
    RelativePath,
    /// File name without extension (e.g. `play`).
    FileStem,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PageGroupMode {
    /// Default: leave standalone images ungrouped, while automatically keeping multi-frame
    /// Aseprite and grid-sliced animations together on one page.
    #[default]
    Auto,
    /// Explicitly disable all automatic co-page grouping (including Aseprite and grid sheets).
    None,
    /// Group all sprites discovered from the same `[[sources]]` entry onto one page.
    Source,
    /// Group sprites sharing the same immediate parent folder (ideal for Flipbook animations).
    ParentDir,
    /// Group sprites sharing the same top-level subdirectory under `source.root`.
    TopDir,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChannelSemanticKind {
    #[default]
    Albedo,
    Emissive,
    Normal,
    #[serde(rename = "normal-directx")]
    NormalDirectX,
    #[serde(rename = "normal-opengl")]
    NormalOpenGl,
    NormalPreserve,
    LinearData,
    Mask,
}

impl ChannelSemanticKind {
    /// Returns `true` for any tangent-space normal map semantic variant.
    #[inline]
    pub const fn is_normal(self) -> bool {
        matches!(
            self,
            Self::Normal | Self::NormalDirectX | Self::NormalOpenGl | Self::NormalPreserve
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PixelFormatKind {
    #[default]
    Rgba8,
    Rgb8,
    Rg8,
    R8,
    R16,
    Rgba16,
    Rgba16f,
}

/// Shared channel ↔ GPU compression compatibility contract enforced identically by
/// `ProjectManifest::validate`, `ProjectManifest::can_use_compression`, and KTX2 encoders.
pub fn validate_channel_compression(
    format: PixelFormatKind,
    semantic: ChannelSemanticKind,
    compression: GpuCompression,
) -> std::result::Result<(), &'static str> {
    match compression {
        GpuCompression::None | GpuCompression::Auto => Ok(()),
        GpuCompression::Bc4 => {
            if matches!(format, PixelFormatKind::R8 | PixelFormatKind::R16) {
                Ok(())
            } else {
                Err("BC4 is single-channel and only supports r8/r16 formats (use `auto` or `bc7`)")
            }
        }
        GpuCompression::Bc5 => {
            if format == PixelFormatKind::Rg8 || semantic.is_normal() {
                Ok(())
            } else {
                Err(
                    "BC5 is two-channel and only supports rg8 or tangent-normal channels (use `auto` or `bc7`)",
                )
            }
        }
        GpuCompression::Bc6h => {
            if semantic.is_normal() {
                Err("BC6H cannot compress TangentNormal channels (use `auto` or `bc5`)")
            } else if format != PixelFormatKind::Rgba16f {
                Err("BC6H requires HDR rgba16f channel format (use `auto` or `bc7` for LDR)")
            } else {
                Ok(())
            }
        }
        GpuCompression::Bc7 => {
            if format == PixelFormatKind::Rgba16f {
                Err("BC7 is LDR and would clamp rgba16f HDR energy (use `auto`, `bc6h`, or `none`)")
            } else {
                Ok(())
            }
        }
        GpuCompression::Uastc | GpuCompression::Astc4x4 => {
            if format == PixelFormatKind::Rgba16f {
                Err(
                    "external toktx UASTC/ASTC4x4 cannot encode rgba16f HDR channels (use `auto`, `bc6h`, or `none`)",
                )
            } else {
                Ok(())
            }
        }
    }
}

/// GPU block-compression mode for KTX2 outputs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GpuCompression {
    /// Uncompressed KTX2 v2.0 (direct GPU upload or external `toktx` input).
    #[default]
    None,
    /// Semantic-aware pure-Rust compression: BC7 (Albedo/Emissive/ORM), BC5 (Normal), BC4 (R8/R16), BC6H (Rgba16F HDR).
    Auto,
    /// Pure-Rust BC4 UNORM (single-channel masks/glyphs, 8 B / 4×4 block).
    Bc4,
    /// Pure-Rust BC5 UNORM with peak-bounded normal fit (tangent normals, 16 B / 4×4 block).
    Bc5,
    /// Pure-Rust BC6H UFLOAT16 (HDR emissive/lightmaps, 16 B / 4×4 block).
    Bc6h,
    /// Pure-Rust BC7 UNORM/SRGB (full RGBA color/PBR, 16 B / 4×4 block).
    Bc7,
    /// External `toktx` UASTC + Zstandard supercompression (`toktx` must be on `PATH`).
    Uastc,
    /// External `toktx` ASTC 4×4 (`toktx` must be on `PATH`).
    Astc4x4,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompressionEffort {
    Fast,
    #[default]
    Balanced,
    Quality,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GutterModeKind {
    #[default]
    Clamp,
    Transparent,
    Mirror,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TextureFormat {
    #[default]
    Png,
    Webp,
    Ktx2,
}

impl TextureFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Ktx2 => "ktx2",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetadataFormat {
    Native,
    Binary,
    Rust,
    TpHash,
    TpArray,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PngCompression {
    Fast,
    #[default]
    Default,
    Best,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildMode {
    #[default]
    Reproducible,
    Incremental,
}

/// Optional CLI overrides applied over a `ProjectManifest`.
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub name: Option<String>,
    pub output_dir: Option<PathBuf>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub fixed_size: Option<bool>,
    pub shape: Option<PageShapeKind>,
    pub multiple_of: Option<u32>,
    pub border: Option<u32>,
    pub gap: Option<u32>,
    pub extrude: Option<u32>,
    pub align: Option<u32>,
    pub allow_rotation: Option<bool>,
    pub trim: Option<bool>,
    pub trim_threshold: Option<u8>,
    pub deduplicate: Option<bool>,
    pub search: Option<SearchTier>,
    pub objective: Option<ObjectiveKind>,
    pub max_pages: Option<u32>,
    pub extract_polygons: Option<bool>,
    pub polygon_inflate: Option<f32>,
    pub mip_levels: Option<u32>,
    pub alpha_bleed: Option<bool>,
    pub bleed_threshold: Option<u8>,
    pub mask_secondary_channels: Option<bool>,
    pub premultiplied_alpha: Option<bool>,
    pub block_align: Option<u32>,
    pub texture: Option<TextureFormat>,
    pub texture_array: Option<bool>,
    pub compression: Option<GpuCompression>,
    pub compression_effort: Option<CompressionEffort>,
    pub metadata: Option<Vec<MetadataFormat>>,
    pub build_mode: Option<BuildMode>,
    pub cache_dir: Option<PathBuf>,
    pub key_mode: Option<KeyMode>,
    pub page_group_mode: Option<PageGroupMode>,
    pub recursive: Option<bool>,
}

fn default_atlas_name() -> String {
    "atlas".into()
}
fn default_max_dim() -> u32 {
    2048
}
fn default_gap() -> u32 {
    2
}
fn default_align() -> u32 {
    1
}
fn default_true() -> bool {
    true
}
fn default_mip_levels() -> u32 {
    1
}
fn default_insane_iterations() -> u32 {
    24
}
fn default_insane_seed() -> u64 {
    0x5EED_C0DE
}
fn default_polygon_max_vertices() -> u32 {
    8
}
fn default_max_buffer_bytes() -> usize {
    512 * 1024 * 1024
}
fn default_output_dir() -> PathBuf {
    PathBuf::from("out")
}
fn default_metadata_formats() -> Vec<MetadataFormat> {
    vec![MetadataFormat::Native]
}
fn default_include_globs() -> Vec<String> {
    vec![
        "**/*.png".into(),
        "**/*.jpg".into(),
        "**/*.jpeg".into(),
        "**/*.webp".into(),
        "**/*.bmp".into(),
        "**/*.tga".into(),
        "**/*.gif".into(),
        "**/*.ase".into(),
        "**/*.aseprite".into(),
        "**/*.exr".into(),
        "**/*.hdr".into(),
    ]
}

fn relative_path_from(target: &Path, base: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let t_comps: Vec<Component<'_>> = target.components().collect();
    let b_comps: Vec<Component<'_>> = base.components().collect();
    // Different prefixes/roots (e.g. different Windows drive letters) -> keep absolute path.
    if t_comps.first() != b_comps.first() {
        return None;
    }
    let mut common = 0usize;
    while common < t_comps.len() && common < b_comps.len() && t_comps[common] == b_comps[common] {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..b_comps.len() {
        rel.push("..");
    }
    for comp in &t_comps[common..] {
        rel.push(comp.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        rel.push(".");
    }
    Some(rel)
}
