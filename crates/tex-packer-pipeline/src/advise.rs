//! Deterministic diagnostics and preset recommendations from source images.
//!
//! [`advise_directory`] discovers and decodes assets. [`advise_decoded_assets`]
//! reuses existing pixels but may scan filenames for PBR pairs when the project
//! has at most one configured channel. Neither function publishes an atlas.
//! Review [`FindingKind::ContractNote`] entries before adopting the suggested settings.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tex_packer_core::PixelView;
use walkdir::WalkDir;

use crate::discover::{DecodedAssetSet, decode_sprites, discover_sprites, normalize_path_key};
use crate::error::Result;
use crate::manifest::{
    ChannelConfig, ChannelSemanticKind, PixelFormatKind, ProjectManifest, SourceSection,
};
use crate::preset::AtlasPreset;

/// Classification of an advisor diagnostic message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindingKind {
    /// Concrete asset-backed recommendation applied to `recommended_manifest`.
    Recommendation,
    /// Informational measurement about the input sprites.
    Info,
    /// Engine / shader contract reminder that cannot be inferred from pixels alone.
    ContractNote,
}

/// One explainable diagnostic item produced by the deterministic asset advisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisorFinding {
    /// Distinguishes a suggested setting, measurement, or renderer requirement.
    pub kind: FindingKind,
    /// Short summary suitable for a report or list.
    pub title: String,
    /// Evidence for the finding or instructions for the renderer.
    pub detail: String,
}

/// Objective pixel & geometry measurements extracted from the user's sprite set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssetMetrics {
    /// Number of decoded sprites with a primary image, including expanded frames.
    pub sprite_count: usize,
    /// Median untrimmed primary width in pixels.
    pub median_width: u32,
    /// Median untrimmed primary height in pixels.
    pub median_height: u32,
    /// Widest primary image in pixels before trimming.
    pub max_width: u32,
    /// Tallest primary image in pixels before trimming.
    pub max_height: u32,
    /// Configured multi-channel set or inferred primary and paired maps. Empty if none were found.
    pub detected_pbr_channels: Vec<ChannelConfig>,
    /// Whether small dimensions, limited palettes, and sharp alpha edges suggest pixel art.
    pub looks_like_pixel_art: bool,
    /// Sprites where at least 1% of visible pixels have partial alpha.
    pub semi_transparent_edge_sprites: usize,
    /// Sprites with bright pixels next to dark transparent texels that can bleed into filtered edges.
    pub dark_fringe_risk_sprites: usize,
    /// Percentage of original area saved by cropping to nonzero alpha, reserving one pixel for empty images.
    pub trim_savings_pct: f64,
    /// Repeated trimmed primary images beyond the first occurrence. Secondary maps are ignored.
    pub duplicate_sprites: usize,
    /// Percentage of trimmed rectangle area with zero alpha, an upper bound on potential overdraw savings.
    pub polygon_overdraw_savings_pct: f64,
    /// Suggested page width and height limit in pixels, accounting for spacing and total trimmed area.
    pub recommended_max_dim: u32,
}

/// Complete, explainable configuration advice produced from inspecting real input assets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdvisorReport {
    /// Renderer profile chosen before adjusting individual settings.
    pub recommended_preset: AtlasPreset,
    /// Copy of the project with the preset and measured adjustments applied.
    pub recommended_manifest: ProjectManifest,
    /// Primary image measurements and channel pairing results.
    pub metrics: AssetMetrics,
    /// Ordered explanations and compatibility notes for the recommendation.
    pub findings: Vec<AdvisorFinding>,
}

/// Known secondary PBR filename suffixes scanned during auto-detection.
const KNOWN_PBR_SUFFIXES: &[(&str, &str, ChannelSemanticKind, PixelFormatKind)] = &[
    (
        "_n",
        "normal",
        ChannelSemanticKind::Normal,
        PixelFormatKind::Rgb8,
    ),
    (
        "_normal",
        "normal",
        ChannelSemanticKind::Normal,
        PixelFormatKind::Rgb8,
    ),
    (
        "_orm",
        "orm",
        ChannelSemanticKind::LinearData,
        PixelFormatKind::Rgb8,
    ),
    (
        "_e",
        "emissive",
        ChannelSemanticKind::Emissive,
        PixelFormatKind::Rgb8,
    ),
    (
        "_emissive",
        "emissive",
        ChannelSemanticKind::Emissive,
        PixelFormatKind::Rgb8,
    ),
    (
        "_r",
        "roughness",
        ChannelSemanticKind::LinearData,
        PixelFormatKind::R8,
    ),
    (
        "_roughness",
        "roughness",
        ChannelSemanticKind::LinearData,
        PixelFormatKind::R8,
    ),
    (
        "_m",
        "metallic",
        ChannelSemanticKind::LinearData,
        PixelFormatKind::R8,
    ),
    (
        "_metallic",
        "metallic",
        ChannelSemanticKind::LinearData,
        PixelFormatKind::R8,
    ),
];

/// Look for known PBR suffixes alongside a base image in the same directory.
/// For example, `hero.png` and `hero_n.png` suggest an albedo and a normal map.
/// Returns an empty list when no pairs are detected.
///
/// This best-effort scan respects recursion and skips nested `excluded_dirs`.
/// It ignores walk errors and does not apply source glob filters. Use
/// [`discover_sprites`] for the definitive set of inputs.
pub fn detect_pbr_channels(
    sources: &[SourceSection],
    base_dir: &Path,
    excluded_dirs: &[PathBuf],
) -> Vec<ChannelConfig> {
    let mut matched_suffixes: Vec<(
        &'static str,
        &'static str,
        ChannelSemanticKind,
        PixelFormatKind,
    )> = Vec::new();
    let mut used_names: HashSet<&'static str> = HashSet::new();
    let excluded_norm: Vec<String> = excluded_dirs
        .iter()
        .map(|d| normalize_path_key(d))
        .collect();

    // Collect stems grouped by parent dir across all configured sources.
    let mut dir_stems: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for source in sources {
        let root = if source.root.is_absolute() {
            source.root.clone()
        } else {
            base_dir.join(&source.root)
        };
        if !root.is_dir() {
            continue;
        }
        let root_norm = normalize_path_key(&root);
        let mut walker = WalkDir::new(&root).sort_by_file_name();
        if !source.recursive {
            walker = walker.max_depth(1);
        }
        let iter = walker.into_iter().filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let p_norm = normalize_path_key(entry.path());
            !excluded_norm
                .iter()
                .any(|ex| *ex != root_norm && p_norm == *ex)
        });
        for entry in iter.flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "webp" | "jpg" | "jpeg" | "bmp" | "tga" | "gif"
            ) {
                continue;
            }
            if let (Some(parent), Some(stem)) =
                (path.parent(), path.file_stem().and_then(|s| s.to_str()))
            {
                dir_stems
                    .entry(parent.to_path_buf())
                    .or_default()
                    .insert(stem.to_string());
            }
        }
    }

    for &(suffix, ch_name, semantic, format) in KNOWN_PBR_SUFFIXES {
        if used_names.contains(ch_name) {
            continue;
        }
        let mut pair_found = false;
        'outer: for stems in dir_stems.values() {
            for stem in stems {
                if let Some(base) = stem.strip_suffix(suffix)
                    && !base.is_empty()
                    && stems.contains(base)
                {
                    pair_found = true;
                    break 'outer;
                }
            }
        }
        if pair_found {
            used_names.insert(ch_name);
            matched_suffixes.push((suffix, ch_name, semantic, format));
        }
    }

    if matched_suffixes.is_empty() {
        return Vec::new();
    }

    let mut channels = Vec::with_capacity(1 + matched_suffixes.len());
    channels.push(ChannelConfig {
        name: "albedo".into(),
        semantic: ChannelSemanticKind::Albedo,
        format: PixelFormatKind::Rgba8,
        suffix: None,
        default_fill: None,
    });
    for (suffix, ch_name, semantic, format) in matched_suffixes {
        channels.push(ChannelConfig {
            name: ch_name.into(),
            semantic,
            format,
            suffix: Some(suffix.into()),
            default_fill: None,
        });
    }
    channels
}

/// Inspects an input directory (or single image file) on disk and returns a deterministic,
/// explainable [`AdvisorReport`] with a ready-to-use `recommended_manifest`.
///
/// Returns an error if discovery or decoding fails, including when no sprites remain.
pub fn advise_directory(input: &Path, output_dir: PathBuf) -> Result<AdvisorReport> {
    let base_dir = Path::new(".");
    let mut probe = ProjectManifest::ad_hoc(input.to_path_buf(), output_dir);
    let excluded = excluded_dirs_for(&probe, base_dir);
    let detected = detect_pbr_channels(&probe.sources, base_dir, &excluded);
    if !detected.is_empty() {
        probe.channels = detected;
    }
    let discovered = discover_sprites(&probe, base_dir)?;
    let decoded = decode_sprites(
        &discovered,
        &probe.channels,
        probe.atlas.max_buffer_bytes,
        None,
    )?;
    Ok(advise_decoded_assets(&decoded, &probe, base_dir))
}

fn excluded_dirs_for(manifest: &ProjectManifest, base_dir: &Path) -> Vec<PathBuf> {
    let resolve = |p: &Path| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    };
    let mut dirs = vec![resolve(&manifest.output.dir)];
    if let Some(ref c) = manifest.build.cache_dir {
        dirs.push(resolve(c));
    }
    dirs
}

/// Computes deterministic asset advice directly from an already-decoded [`DecodedAssetSet`]
/// (zero extra disk decoding — suitable for instant live feedback in `tex-packer-gui`).
pub fn advise_decoded_assets(
    assets: &DecodedAssetSet,
    current_manifest: &ProjectManifest,
    base_dir: &Path,
) -> AdvisorReport {
    let detected_pbr = if current_manifest.channels.len() > 1 {
        current_manifest.channels.clone()
    } else {
        let excluded = excluded_dirs_for(current_manifest, base_dir);
        detect_pbr_channels(&current_manifest.sources, base_dir, &excluded)
    };

    let mut widths: Vec<u32> = Vec::with_capacity(assets.sprites.len());
    let mut heights: Vec<u32> = Vec::with_capacity(assets.sprites.len());
    let mut max_w = 0u32;
    let mut max_h = 0u32;

    let mut total_orig_area: u128 = 0;
    let mut total_trimmed_area: u128 = 0;
    let mut total_opaque_pixels: u128 = 0;
    let mut semi_transparent_edge_sprites = 0usize;
    let mut dark_fringe_risk_sprites = 0usize;
    let mut pixel_art_votes = 0usize;
    let mut unique_trimmed_hashes: HashSet<[u8; 32]> = HashSet::with_capacity(assets.sprites.len());
    let mut duplicate_sprites = 0usize;

    for sprite in &assets.sprites {
        let Some(primary_buf) = sprite.channels.first().and_then(|c| c.as_ref()) else {
            continue;
        };
        let view = primary_buf.as_view();
        let w = view.width();
        let h = view.height();
        widths.push(w);
        heights.push(h);
        max_w = max_w.max(w);
        max_h = max_h.max(h);
        total_orig_area += w as u128 * h as u128;

        let stats = inspect_primary_pixels(view);
        total_trimmed_area += stats.trimmed_area as u128;
        total_opaque_pixels += stats.opaque_pixels as u128;
        if stats.has_semi_transparent_edge {
            semi_transparent_edge_sprites += 1;
        }
        if stats.has_dark_transparent_fringe {
            dark_fringe_risk_sprites += 1;
        }
        if stats.looks_like_pixel_art {
            pixel_art_votes += 1;
        }
        if !unique_trimmed_hashes.insert(stats.trimmed_hash) {
            duplicate_sprites += 1;
        }
    }

    widths.sort_unstable();
    heights.sort_unstable();
    let median_width = median_u32(&widths);
    let median_height = median_u32(&heights);
    let sprite_count = widths.len();

    let trim_savings_pct = if total_orig_area > 0 {
        ((total_orig_area.saturating_sub(total_trimmed_area)) as f64 / total_orig_area as f64)
            * 100.0
    } else {
        0.0
    };
    let polygon_overdraw_savings_pct = if total_trimmed_area > 0 {
        ((total_trimmed_area.saturating_sub(total_opaque_pixels)) as f64
            / total_trimmed_area as f64)
            * 100.0
    } else {
        0.0
    };

    let looks_like_pixel_art = sprite_count > 0
        && median_width.max(median_height) <= 64
        && (pixel_art_votes as f64 / sprite_count as f64) >= 0.70
        && (semi_transparent_edge_sprites as f64 / sprite_count as f64) < 0.15;

    // Choose the cleanest honest preset without silently guessing PMA or mip requirements.
    let has_pbr = detected_pbr.len() > 1;
    let recommended_preset = if has_pbr {
        AtlasPreset::PbrMulti
    } else if looks_like_pixel_art {
        AtlasPreset::PixelArt
    } else if trim_savings_pct >= 12.0 || sprite_count >= 40 {
        AtlasPreset::Sprite2d
    } else {
        AtlasPreset::Quad2d
    };

    let mut recommended_manifest = current_manifest.clone();
    recommended_preset.apply_to(&mut recommended_manifest);
    // Use the preset's effective reservation, including mip gutters. Take the
    // original extent as a conservative upper bound even when trimming is on.
    let max_side = max_w.max(max_h);
    let reserved_side = recommended_manifest
        .to_core_options()
        .ok()
        .and_then(|o| o.sampling.effective_spacing(o.spacing).ok())
        .and_then(|s| {
            let origin = s.border.checked_next_multiple_of(s.align)?;
            let size = max_side
                .checked_add(s.extrude.checked_mul(2)?)?
                .checked_add(s.gap)?
                .checked_next_multiple_of(s.align)?;
            origin.checked_add(size)?.checked_add(s.border)
        })
        .unwrap_or(max_side);
    let recommended_max_dim = recommend_page_dimension(reserved_side, total_trimmed_area);
    recommended_manifest.atlas.max_width = recommended_max_dim;
    recommended_manifest.atlas.max_height = recommended_max_dim;
    if has_pbr {
        recommended_manifest.channels = detected_pbr.clone();
    }
    // Tailor alpha bleed objectively to measured fringe risk (skip on pixel art!).
    if !looks_like_pixel_art {
        recommended_manifest.sampling.alpha_bleed =
            dark_fringe_risk_sprites > 0 || semi_transparent_edge_sprites > 0;
    }
    recommended_manifest.atlas.deduplicate = duplicate_sprites > 0 || sprite_count >= 8;

    let mut findings = Vec::new();

    if has_pbr {
        let names: Vec<&str> = detected_pbr.iter().map(|c| c.name.as_str()).collect();
        findings.push(AdvisorFinding {
            kind: FindingKind::Recommendation,
            title: format!("Detected multi-channel PBR set ({})", names.join(", ")),
            detail: "Paired channels share one geometric layout with normal maps kept upright and 4×4 GPU block alignment."
                .into(),
        });
    } else if looks_like_pixel_art {
        findings.push(AdvisorFinding {
            kind: FindingKind::Recommendation,
            title: format!(
                "Detected pixel-art sprites (median {median_width}×{median_height}, crisp binary alpha)"
            ),
            detail: "Disabled alpha bleeding, mipmaps, and rotation so Nearest filtering stays pixel-crisp."
                .into(),
        });
    } else {
        findings.push(AdvisorFinding {
            kind: FindingKind::Recommendation,
            title: format!("Recommended preset: {}", recommended_preset.label()),
            detail: recommended_preset.contract_summary().into(),
        });
    }

    if !looks_like_pixel_art && dark_fringe_risk_sprites > 0 {
        findings.push(AdvisorFinding {
            kind: FindingKind::Recommendation,
            title: format!(
                "Dark transparent fringe risk on {dark_fringe_risk_sprites}/{sprite_count} sprite(s)"
            ),
            detail: "Enabled alpha_bleed = true (alpha dilation) to eliminate dark halos under bilinear filtering without altering your shader blend mode."
                .into(),
        });
    }

    if trim_savings_pct >= 5.0 {
        findings.push(AdvisorFinding {
            kind: FindingKind::Info,
            title: format!("Alpha trimming saves ~{trim_savings_pct:.1}% atlas pixels"),
            detail: if recommended_manifest.atlas.trim {
                "Trimming is enabled; source crop offsets are preserved in atlas metadata.".into()
            } else {
                "Quad 2D keeps trimming off for zero-offset compatibility; switch to `sprite-2d` if your engine applies crop offsets."
                    .into()
            },
        });
    }

    if duplicate_sprites > 0 {
        findings.push(AdvisorFinding {
            kind: FindingKind::Recommendation,
            title: format!(
                "Found {duplicate_sprites} pixel-identical duplicate sprite(s)"
            ),
            detail: "Pixel-exact deduplication shares one physical region across duplicate keys with zero visual loss."
                .into(),
        });
    }

    if polygon_overdraw_savings_pct >= 25.0 {
        findings.push(AdvisorFinding {
            kind: FindingKind::ContractNote,
            title: format!(
                "~{polygon_overdraw_savings_pct:.0}% transparent overdraw inside sprite bounds"
            ),
            detail: "Optional: enable `extract_polygons = true` if your renderer draws polygon sprite meshes (leave off for quad UI / 9-slice)."
                .into(),
        });
    }

    // Always surface honest renderer contract notes where engines diverge in reality.
    if recommended_manifest.atlas.allow_rotation || recommended_manifest.atlas.trim {
        findings.push(AdvisorFinding {
            kind: FindingKind::ContractNote,
            title: "Engine contract: rotation & trim offsets".into(),
            detail: "Stock Bevy `TextureAtlasLayout` expects upright untrimmed quads (`--preset quad-2d`); Godot `AtlasTexture` expects upright rects (`--no-rotation`). PixiJS, Phaser, and custom UV shaders consume both."
                .into(),
        });
    }

    if recommended_manifest.output.texture == crate::manifest::TextureFormat::Ktx2 {
        findings.push(AdvisorFinding {
            kind: FindingKind::ContractNote,
            title: "KTX2 output format note".into(),
            detail: "Built-in KTX2 writes uncompressed RGBA8/RGB8 with artifact-free per-sprite mip chains—upload directly to wgpu/Vulkan or pass to `toktx --uastc` for BC7/ASTC compression."
                .into(),
        });
    }

    findings.push(AdvisorFinding {
        kind: FindingKind::ContractNote,
        title: "Premultiplied alpha kept off by default".into(),
        detail: "Enable `premultiplied_alpha = true` only if your engine/shader blends with `ONE, ONE_MINUS_SRC_ALPHA` (mismatching blend modes causes dark outlines or washed-out edges)."
            .into(),
    });

    AdvisorReport {
        recommended_preset,
        recommended_manifest,
        metrics: AssetMetrics {
            sprite_count,
            median_width,
            median_height,
            max_width: max_w,
            max_height: max_h,
            detected_pbr_channels: detected_pbr,
            looks_like_pixel_art,
            semi_transparent_edge_sprites,
            dark_fringe_risk_sprites,
            trim_savings_pct,
            duplicate_sprites,
            polygon_overdraw_savings_pct,
            recommended_max_dim,
        },
        findings,
    }
}

struct PrimaryPixelStats {
    trimmed_area: u64,
    opaque_pixels: u64,
    has_semi_transparent_edge: bool,
    has_dark_transparent_fringe: bool,
    looks_like_pixel_art: bool,
    trimmed_hash: [u8; 32],
}

fn inspect_primary_pixels(view: PixelView<'_>) -> PrimaryPixelStats {
    let w = view.width();
    let h = view.height();
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    let mut opaque_pixels = 0u64;
    let mut semi_pixels = 0u64;
    let mut has_dark_fringe = false;
    let mut palette: HashSet<[u8; 4]> = HashSet::new();
    let mut palette_overflow = false;

    for y in 0..h {
        for x in 0..w {
            let p = view.pixel_rgba(x, y);
            let a = p[3];
            if a > 0 {
                opaque_pixels += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                if a < 255 {
                    semi_pixels += 1;
                }
                if !palette_overflow {
                    palette.insert(p);
                    if palette.len() > 64 {
                        palette_overflow = true;
                    }
                }
                if !has_dark_fringe {
                    // Check 4-neighbors for fully transparent dark pixels `(0,0,0,0)` that cause bilinear black halos.
                    let neighbors = [
                        (x > 0).then(|| (x - 1, y)),
                        (x + 1 < w).then(|| (x + 1, y)),
                        (y > 0).then(|| (x, y - 1)),
                        (y + 1 < h).then(|| (x, y + 1)),
                    ];
                    for (nx, ny) in neighbors.into_iter().flatten() {
                        let np = view.pixel_rgba(nx, ny);
                        if np[3] == 0
                            && (np[0] as u16 + np[1] as u16 + np[2] as u16) <= 15
                            && (p[0] as u16 + p[1] as u16 + p[2] as u16) >= 60
                        {
                            has_dark_fringe = true;
                            break;
                        }
                    }
                }
            }
        }
    }

    let mut hasher = blake3::Hasher::new();
    let trimmed_area = if opaque_pixels > 0 {
        let tw = max_x - min_x + 1;
        let th = max_y - min_y + 1;
        hasher.update(&tw.to_le_bytes());
        hasher.update(&th.to_le_bytes());
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                hasher.update(&view.pixel_rgba(x, y));
            }
        }
        tw as u64 * th as u64
    } else {
        hasher.update(&[0u8; 8]);
        1
    };

    let has_semi_transparent_edge =
        opaque_pixels > 0 && (semi_pixels as f64 / opaque_pixels as f64) >= 0.01;
    let looks_like_pixel_art =
        w.max(h) <= 64 && !has_semi_transparent_edge && !palette_overflow && palette.len() <= 48;

    PrimaryPixelStats {
        trimmed_area,
        opaque_pixels,
        has_semi_transparent_edge,
        has_dark_transparent_fringe: has_dark_fringe,
        looks_like_pixel_art,
        trimmed_hash: *hasher.finalize().as_bytes(),
    }
}

fn median_u32(sorted: &[u32]) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        sorted[mid - 1].midpoint(sorted[mid])
    }
}

fn recommend_page_dimension(max_sprite_dim: u32, total_trimmed_area: u128) -> u32 {
    let padded_area = ((total_trimmed_area as f64) * 1.35).sqrt().ceil() as u32;
    let needed = max_sprite_dim.max(padded_area).max(64);
    for cand in [512u32, 1024, 2048, 4096, 8192] {
        if cand >= needed {
            return cand;
        }
    }
    // Cap at 4096 for multi-page atlases when total sprite area exceeds an 8K sheet.
    if max_sprite_dim <= 4096 {
        4096
    } else {
        max_sprite_dim
            .checked_next_power_of_two()
            .unwrap_or(u32::MAX)
            .min(16384)
    }
}
