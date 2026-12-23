//! Deterministic source discovery, PBR pairing, and parallel frame decoding.
//!
//! [`discover_sprites`] filters directory entries before pairing secondary maps.
//! The internal `SourceFilePartition` retains all files sharing a normalized stem.
//! For example, with suffix `_n`, `hero_n.png` pairs with `hero.png` in the same
//! directory. Without a matching primary it remains a sprite. Ambiguous candidates
//! and unassigned matches are errors.
//!
//! [`decode_sprites`] expands sheets and animations in discovery order. Later
//! `[[sprite_rules]]` override earlier fields for matching base or frame keys,
//! then `<stem>.meta.toml` supplies final overrides. [`DecodedAssetSet::input_files`]
//! keeps even fully skipped sheets protected from output writes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use globset::{Glob, GlobMatcher, GlobSet, GlobSetBuilder};
use rayon::prelude::*;
use serde::Deserialize;
use tex_packer_core::compositing::{decode_normal_pixel_f32, encode_normal_pixel_f32};
use tex_packer_core::{
    AnimationDirection, ChannelSpec, ColorSpace, Extent, PixelBuffer, PixelFormat, SpriteInput,
    f32_to_f16,
};
use walkdir::WalkDir;

use crate::aseprite::parse_aseprite;
use crate::error::{PipelineError, Result};
use crate::manifest::{
    ChannelConfig, GridSliceConfig, KeyMode, PageGroupMode, ProjectManifest, SourceSection,
    SpriteRule,
};
pub use crate::paths::{normalize_path_key, path_is_within};
use crate::paths::{normalize_rel_path, resolve_path};

const MAX_EXPANDED_SPRITES_PER_SOURCE: usize = 65_536;
const MAX_ANIMATION_FRAME_REFS: usize = 262_144;

#[inline]
fn is_internal_staging_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == ".tex-packer.lock"
        || name == ".tex-packer-tx.json"
        || name.starts_with(".tex-packer-tmp-")
        || name.starts_with(".tex-packer-bak-")
}

/// Optional per-sprite sidecar metadata file (`<stem>.meta.toml`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpriteSidecar {
    #[serde(default)]
    pub pivot: Option<[f32; 2]>,
    #[serde(default)]
    pub nine_slice: Option<[u32; 4]>,
    #[serde(default)]
    pub allow_rotation: Option<bool>,
    #[serde(default)]
    pub page_group: Option<String>,
}

/// Discovered animation clip referencing sprite keys prior to final atlas sprite-index resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredAnimation {
    /// Clip identifier derived from the source key and optional tag.
    pub name: String,
    /// `(sprite_key, duration_ms)` pairs in clip order.
    pub frames: Vec<(String, u32)>,
    /// Order in which a player traverses the frame list.
    pub direction: AnimationDirection,
    /// Explicit repeat count when supplied by the source tag.
    pub repeat: Option<u32>,
}

/// One discovered sprite on disk (primary image + optional matched secondary channels).
#[derive(Debug, Clone)]
pub struct DiscoveredSprite {
    /// Logical key before adding any frame or tile suffix.
    pub key: String,
    /// Path to the source image, sprite sheet, or Aseprite document.
    pub primary_path: PathBuf,
    /// Paths in manifest channel order. Slot zero is the primary and missing secondary maps are `None`.
    pub channel_paths: Vec<Option<PathBuf>>,
    /// Stable identifier for sprites that must share a page, when grouped.
    pub page_group: Option<u32>,
    /// Canonical order-independent group label used to derive [`Self::page_group`] and
    /// invalidate layout caches when grouping semantics change.
    pub page_group_label: Option<String>,
    /// Source-level co-page group label prior to `[[sprite_rules]]` and sidecar overrides,
    /// retained so expanded frames evaluate rules once in exact declaration order.
    pub(crate) base_page_group_label: Option<String>,
    /// Resolved normalized pivot from `[[sprite_rules]]` or `<stem>.meta.toml`.
    pub pivot: Option<[f32; 2]>,
    /// Resolved 9-slice insets `[left, top, right, bottom]` from rules or sidecar.
    pub nine_slice: Option<[u32; 4]>,
    /// Optional per-sprite rotation override.
    pub allow_rotation: Option<bool>,
    /// Optional uniform grid slicing config for sprite sheets.
    pub grid: Option<GridSliceConfig>,
    /// Whether `.9.png` Android 9-patch guide border parsing is enabled for this source.
    pub parse_nine_patch: bool,
    /// Whether multi-frame Aseprite or grid sprite sheets should be grouped onto one page by default.
    pub group_animations: bool,
    /// True when the primary file is an Aseprite `.ase` / `.aseprite` document.
    pub is_aseprite: bool,
    /// Optional sidecar `.meta.toml` path read for overwrite protection and fingerprinting.
    pub sidecar_path: Option<PathBuf>,
    /// Sidecar overrides retained separately so expanded keys (Aseprite/grid) still let sidecar win over glob rules.
    pub(crate) sidecar_overrides: SpriteSidecar,
    /// Shared compiled manifest rules applied to expanded frame/tile keys as well.
    pub(crate) sprite_rules: Arc<Vec<(GlobMatcher, SpriteRule)>>,
    /// Discovery fingerprint of the manifest/base_dir that produced this item.
    pub discovery_fingerprint: Option<[u8; 32]>,
}

/// One decoded sprite with `Arc`-shared pixel buffers (zero pixel cloning across GUI repacks).
#[derive(Debug, Clone)]
pub struct DecodedSprite {
    /// Unique logical key after frame or grid expansion.
    pub key: String,
    /// Original primary file, shared by frames from the same sheet.
    pub primary_path: PathBuf,
    /// All disk paths read for this sprite across primary + secondary channels (used for overwrite safety).
    pub source_paths: Vec<PathBuf>,
    /// BLAKE3 fingerprint of the frame kind, key, and decoded channel content.
    /// Co-page groups are excluded so unrelated grouping changes do not invalidate unchanged pixels.
    pub content_hash: [u8; 32],
    /// Exact per-channel decoded pixel hashes (`None` when this sprite omits the channel),
    /// ensuring page render cache invalidation is sound across channel reordering and transforms.
    pub channel_hashes: Vec<Option<[u8; 32]>>,
    /// Aligned 1:1 with `DecodedAssetSet::channel_specs`; `channels[0]` is always `Some`.
    pub channels: Vec<Option<Arc<PixelBuffer>>>,
    /// Optional deterministic co-page affinity group ID.
    pub page_group: Option<u32>,
    /// Canonical order-independent co-page group label, if grouped.
    pub page_group_label: Option<String>,
    /// Resolved anchor in normalized source coordinates.
    pub pivot: Option<[f32; 2]>,
    /// Resolved `[left, top, right, bottom]` insets in source pixels.
    pub nine_slice: Option<[u32; 4]>,
    /// Per-sprite rotation permission, subject to atlas and channel restrictions.
    pub allow_rotation: Option<bool>,
}

/// Decoded sprites ready for zero-copy `Atlas::prepare` in deterministic discovery order.
#[derive(Debug, Clone)]
pub struct DecodedAssetSet {
    /// Logical sprites in discovery order, with frames in source order.
    pub sprites: Vec<DecodedSprite>,
    /// Channel definitions in the same order as [`DecodedSprite::channels`].
    pub channel_specs: Vec<ChannelSpec>,
    /// Every input file path read during discovery/decoding (primary, secondary, sidecar),
    /// including files whose grid tiles were all skipped as empty — used for overwrite & stale protection.
    pub input_files: Vec<PathBuf>,
    /// Animations extracted from Aseprite tags or grid-sliced sprite sheets.
    pub animations: Vec<DiscoveredAnimation>,
    /// BLAKE3 hash covering all sprite keys, per-sprite content hashes, metadata, co-page labels, animations, and channel specs.
    pub input_fingerprint: [u8; 32],
    /// Optional BLAKE3 fingerprint of the discovery inputs (`sources`, `channels`, `sprite_rules`, `base_dir`,
    /// `page_group_mode`, buffer limits) used to validate `BuildRequest::preloaded_assets`.
    pub discovery_fingerprint: Option<[u8; 32]>,
}

/// Computes a deterministic BLAKE3 fingerprint over all manifest & base-dir parameters that affect
/// sprite discovery, secondary channel pairing, co-page group assignment, or pixel decoding.
pub fn discovery_fingerprint(manifest: &ProjectManifest, base_dir: &Path) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"tex-packer-discovery-v1\0");
    h.update(normalize_path_key(base_dir).as_bytes());
    h.update(&[0u8]);
    h.update(normalize_path_key(&resolve_path(base_dir, &manifest.output.dir)).as_bytes());
    h.update(&[0u8]);
    match &manifest.build.cache_dir {
        Some(dir) => {
            h.update(&[1u8]);
            h.update(normalize_path_key(&resolve_path(base_dir, dir)).as_bytes());
            h.update(&[0u8]);
        }
        None => {
            h.update(&[0u8]);
        }
    }
    h.update(&(manifest.atlas.max_buffer_bytes as u64).to_le_bytes());

    h.update(&(manifest.sources.len() as u64).to_le_bytes());
    for src in &manifest.sources {
        h.update(normalize_path_key(&resolve_path(base_dir, &src.root)).as_bytes());
        h.update(&[0u8, u8::from(src.recursive)]);
        h.update(&(src.include.len() as u64).to_le_bytes());
        for pat in &src.include {
            h.update(pat.as_bytes());
            h.update(&[0u8]);
        }
        h.update(&(src.exclude.len() as u64).to_le_bytes());
        for pat in &src.exclude {
            h.update(pat.as_bytes());
            h.update(&[0u8]);
        }
        h.update(&[
            src.key_mode as u8,
            src.page_group_mode as u8,
            match src.group_animations {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            },
            u8::from(src.parse_nine_patch),
        ]);
        if let Some(ref grid) = src.grid {
            h.update(&[1u8]);
            h.update(&grid.tile_width.to_le_bytes());
            h.update(&grid.tile_height.to_le_bytes());
            h.update(&grid.margin.to_le_bytes());
            h.update(&grid.spacing.to_le_bytes());
            h.update(&[u8::from(grid.skip_empty)]);
            match grid.animation_fps {
                Some(fps) => {
                    h.update(&[1u8]);
                    h.update(&fps.to_le_bytes());
                }
                None => {
                    h.update(&[0u8]);
                }
            }
        } else {
            h.update(&[0u8]);
        }
        match &src.key_prefix {
            Some(prefix) => {
                h.update(&[1u8]);
                h.update(prefix.as_bytes());
                h.update(&[0u8]);
            }
            None => {
                h.update(&[0u8]);
            }
        }
    }

    if let Ok(rules_json) = serde_json::to_vec(&manifest.sprite_rules) {
        h.update(&(rules_json.len() as u64).to_le_bytes());
        h.update(&rules_json);
    }

    let specs: Vec<ChannelSpec> = if manifest.channels.is_empty() {
        vec![ChannelSpec::albedo()]
    } else {
        manifest
            .channels
            .iter()
            .map(ChannelConfig::to_spec)
            .collect()
    };
    h.update(&(specs.len() as u64).to_le_bytes());
    for (idx, spec) in specs.iter().enumerate() {
        h.update(spec.name.as_bytes());
        h.update(&[0u8, spec.format as u8]);
        h.update(&spec.default_fill);
        match manifest.channels.get(idx).and_then(|c| c.suffix.as_deref()) {
            Some(suf) => {
                h.update(&[1u8]);
                h.update(suf.as_bytes());
                h.update(&[0u8]);
            }
            None => {
                h.update(&[0u8]);
            }
        }
        let sem_tag: u8 = match spec.semantic {
            tex_packer_core::ChannelSemantic::ColorSrgb => 0,
            tex_packer_core::ChannelSemantic::TangentNormal { rotation } => 10 + rotation as u8,
            tex_packer_core::ChannelSemantic::LinearData => 2,
        };
        h.update(&[sem_tag]);
    }

    *h.finalize().as_bytes()
}

/// Derives an order-independent, non-zero `u32` group ID from a canonical co-page group label.
fn stable_page_group_id(label: &str) -> u32 {
    let mut h = blake3::Hasher::new();
    h.update(b"tex-packer-page-group-v1\0");
    h.update(label.as_bytes());
    let digest = h.finalize();
    let bytes = digest.as_bytes();
    let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if raw == 0 { 1 } else { raw }
}

impl DecodedAssetSet {
    /// Borrows all decoded buffers as zero-copy [`SpriteInput`] descriptors for `tex-packer-core`.
    /// Borrow the decoded buffers as core inputs, preserving grouping and sprite metadata.
    pub fn as_sprite_inputs(&self) -> Vec<SpriteInput<'_>> {
        self.sprites
            .iter()
            .map(|sprite| {
                let mut input = SpriteInput::multi(sprite.key.clone());
                if let Some(pg) = sprite.page_group {
                    input = input.page_group(pg);
                }
                if let Some(p) = sprite.pivot {
                    input = input.pivot(p[0], p[1]);
                }
                if let Some(ns) = sprite.nine_slice {
                    input = input.nine_slice(ns[0], ns[1], ns[2], ns[3]);
                }
                if let Some(rot) = sprite.allow_rotation {
                    input = input.allow_rotation(rot);
                }
                for (ch_idx, buf_opt) in sprite.channels.iter().enumerate() {
                    if let Some(buf) = buf_opt {
                        input =
                            input.channel(self.channel_specs[ch_idx].name.clone(), buf.as_view());
                    }
                }
                input
            })
            .collect()
    }
}

/// Deterministically discovers all matching sprites across configured `[[sources]]`.
///
/// Directory walks skip nested output and cache directories distinct from
/// the source root. Include and exclude globs run before pairing. Explicit
/// file roots bypass filtering. Results are ordered by logical sprite key.
///
/// Returns an error for traversal failures, invalid globs or sidecars, ambiguous
/// secondary maps, duplicate keys, or a project with no matching inputs.
pub fn discover_sprites(
    manifest: &ProjectManifest,
    base_dir: &Path,
) -> Result<Vec<DiscoveredSprite>> {
    let secondary_channels: Vec<(usize, &str)> = manifest
        .channels
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(idx, ch)| ch.suffix.as_deref().map(|s| (idx, s)))
        .collect();
    let channel_count = manifest.channels.len().max(1);

    let out_dir_norm = normalize_path_key(&resolve_path(base_dir, &manifest.output.dir));
    let cache_dir_norm = manifest
        .build
        .cache_dir
        .as_ref()
        .map(|d| normalize_path_key(&resolve_path(base_dir, d)));

    let disc_fp = discovery_fingerprint(manifest, base_dir);
    let compiled_rules: Arc<Vec<(GlobMatcher, SpriteRule)>> = Arc::new(
        manifest
            .sprite_rules
            .iter()
            .map(|rule| {
                let matcher = Glob::new(&rule.pattern)
                    .map_err(|err| PipelineError::Glob {
                        pattern: rule.pattern.clone(),
                        reason: err.to_string(),
                    })?
                    .compile_matcher();
                Ok((matcher, rule.clone()))
            })
            .collect::<Result<Vec<_>>>()?,
    );
    let mut by_key: BTreeMap<String, DiscoveredSprite> = BTreeMap::new();

    for (src_idx, source) in manifest.sources.iter().enumerate() {
        let root = resolve_path(base_dir, &source.root);
        if !root.exists() {
            return Err(PipelineError::Walk {
                path: root,
                reason: "source root directory does not exist".into(),
            });
        }
        let root_norm = normalize_path_key(&root);

        let include_set = build_glob_set(&source.include)?;
        let exclude_set = build_glob_set(&source.exclude)?;

        let mut matched_files: Vec<PathBuf> = Vec::new();
        if root.is_file() {
            matched_files.push(root.clone());
        } else {
            let mut walker = WalkDir::new(&root).sort_by_file_name();
            if !source.recursive {
                walker = walker.max_depth(1);
            }
            let iter = walker.into_iter().filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let entry_norm = normalize_path_key(entry.path());
                // Skip nested output directory or cache directory (when distinct from `root` itself).
                if out_dir_norm != root_norm && entry_norm == out_dir_norm {
                    return false;
                }
                if let Some(ref c_norm) = cache_dir_norm
                    && *c_norm != root_norm
                    && entry_norm == *c_norm
                {
                    return false;
                }
                true
            });
            for entry in iter {
                let entry = entry.map_err(|err| PipelineError::Walk {
                    path: err.path().unwrap_or(&root).to_path_buf(),
                    reason: err.to_string(),
                })?;
                if entry.file_type().is_file() {
                    let path = entry.into_path();
                    if is_internal_staging_file(&path) {
                        continue;
                    }
                    let rel = normalize_rel_path(&root, &path);
                    if include_set.is_match(&rel) && !exclude_set.is_match(&rel) {
                        matched_files.push(path);
                    }
                }
            }
        }

        // Canonical deterministic lexical order by normalized relative path.
        matched_files.sort_by(|a, b| {
            let ra = normalize_rel_path(&root, a);
            let rb = normalize_rel_path(&root, b);
            ra.cmp(&rb)
        });

        let partition = SourceFilePartition::build(
            &matched_files,
            &secondary_channels,
            source.parse_nine_patch,
        );
        let mut assigned_file_keys: HashSet<String> = HashSet::with_capacity(matched_files.len());

        for &path in partition.primaries() {
            let is_aseprite = is_aseprite_path(path);
            let is_nine_patch = source.parse_nine_patch && !is_aseprite && is_nine_patch_path(path);

            let mut key = compute_sprite_key(source, &root, path)?;
            if is_nine_patch && let Some(stripped) = key.strip_suffix(".9") {
                key = stripped.to_string();
            }
            if let Some(existing) = by_key.get(&key) {
                return Err(PipelineError::DuplicateSpriteKey {
                    key,
                    first: existing.primary_path.clone(),
                    second: path.clone(),
                });
            }

            let mut channel_paths = vec![None; channel_count];
            channel_paths[0] = Some(path.clone());
            assigned_file_keys.insert(normalize_path_key(path));

            if !secondary_channels.is_empty() {
                for &(ch_idx, suffix) in &secondary_channels {
                    if let Some(chosen) = partition.resolve_secondary(
                        path,
                        &key,
                        &manifest.channels[ch_idx].name,
                        suffix,
                    )? {
                        assigned_file_keys.insert(normalize_path_key(chosen));
                        channel_paths[ch_idx] = Some(chosen.clone());
                    }
                }
            }

            let base_page_group_label = match source.page_group_mode {
                PageGroupMode::Auto | PageGroupMode::None => None,
                PageGroupMode::Source => Some(format!("src:{src_idx}")),
                PageGroupMode::ParentDir => {
                    let rel = normalize_rel_path(&root, path);
                    let dir = rel
                        .rsplit_once('/')
                        .map(|(parent, _)| parent)
                        .unwrap_or(".");
                    Some(format!("src:{src_idx}/parent:{dir}"))
                }
                PageGroupMode::TopDir => {
                    let rel = normalize_rel_path(&root, path);
                    let top = rel.split_once('/').map(|(first, _)| first).unwrap_or(".");
                    Some(format!("src:{src_idx}/top:{top}"))
                }
            };
            let mut page_group_label = base_page_group_label.clone();

            let mut pivot: Option<[f32; 2]> = None;
            let mut nine_slice: Option<[u32; 4]> = None;
            let mut allow_rotation: Option<bool> = None;

            apply_matching_rules(
                &compiled_rules,
                &key,
                &mut pivot,
                &mut nine_slice,
                &mut allow_rotation,
                &mut page_group_label,
            );

            // Optional `<stem>.meta.toml` sidecar overrides glob rules.
            let mut sidecar_path: Option<PathBuf> = None;
            let mut sidecar_overrides = SpriteSidecar::default();
            if let (Some(parent), Some(stem)) = (path.parent(), path.file_stem()) {
                let sc_path = parent.join(format!("{}.meta.toml", stem.to_string_lossy()));
                if sc_path.is_file() {
                    let text =
                        std::fs::read_to_string(&sc_path).map_err(|source| PipelineError::Io {
                            path: sc_path.clone(),
                            source,
                        })?;
                    let sc: SpriteSidecar =
                        toml::from_str(&text).map_err(|err| PipelineError::ManifestParse {
                            path: sc_path.clone(),
                            reason: err.to_string(),
                        })?;
                    if let Some(p) = sc.pivot
                        && (!p[0].is_finite() || !p[1].is_finite())
                    {
                        return Err(PipelineError::ManifestParse {
                            path: sc_path.clone(),
                            reason: "sidecar pivot must be finite".into(),
                        });
                    }
                    apply_sidecar_overrides(
                        &sc,
                        &mut pivot,
                        &mut nine_slice,
                        &mut allow_rotation,
                        &mut page_group_label,
                    );
                    sidecar_overrides = sc;
                    sidecar_path = Some(sc_path);
                }
            }

            let page_group = page_group_label.as_deref().map(stable_page_group_id);

            by_key.insert(
                key.clone(),
                DiscoveredSprite {
                    key,
                    primary_path: path.clone(),
                    channel_paths,
                    page_group,
                    page_group_label,
                    base_page_group_label,
                    pivot,
                    nine_slice,
                    allow_rotation,
                    grid: source.grid.clone(),
                    parse_nine_patch: source.parse_nine_patch,
                    group_animations: source.should_group_animations(),
                    is_aseprite,
                    sidecar_path,
                    sidecar_overrides,
                    sprite_rules: Arc::clone(&compiled_rules),
                    discovery_fingerprint: Some(disc_fp),
                },
            );
        }

        // Structural safety conservation invariant: EVERY matched input file in this source MUST
        // be owned either as a primary sprite or as an attached secondary channel (so overwrite
        // protection & stale cleanup can never drop a matched user file).
        SourceFilePartition::verify_conservation(&matched_files, &assigned_file_keys)?;
    }

    if by_key.is_empty() {
        return Err(PipelineError::NoInputsFound);
    }

    Ok(by_key.into_values().collect())
}

/// Decode sources in parallel and fingerprint the resulting pixels with BLAKE3.
///
/// Pass the same channel configuration used for discovery. An empty slice
/// selects the default albedo channel. The decoder checks image dimensions
/// against `max_buffer_bytes` before allocating full pixel buffers.
///
/// Returns an error on cancellation, incompatible channel dimensions, duplicate
/// expanded keys, or when no sprites remain after empty tiles are skipped.
pub fn decode_sprites(
    discovered: &[DiscoveredSprite],
    channel_configs: &[ChannelConfig],
    max_buffer_bytes: usize,
    cancel: Option<&AtomicBool>,
) -> Result<DecodedAssetSet> {
    let channel_specs: Vec<ChannelSpec> = if channel_configs.is_empty() {
        vec![ChannelSpec::albedo()]
    } else {
        channel_configs.iter().map(ChannelConfig::to_spec).collect()
    };

    // Collect EVERY discovered input path (primary, secondary, sidecar) unconditionally BEFORE
    // grid `skip_empty` can drop transparent sheets so overwrite protection & stale cleanup cover all inputs!
    let mut all_input_files: Vec<PathBuf> = Vec::new();
    let mut seen_input_keys: HashSet<String> = HashSet::new();
    for item in discovered {
        for p in std::iter::once(&item.primary_path)
            .chain(item.channel_paths.iter().flatten())
            .chain(item.sidecar_path.iter())
        {
            if seen_input_keys.insert(normalize_path_key(p)) {
                all_input_files.push(p.clone());
            }
        }
    }

    let decoded_batches: Vec<Result<(Vec<DecodedSprite>, Vec<DiscoveredAnimation>)>> = discovered
        .par_iter()
        .map(|item| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(PipelineError::Cancelled);
            }

            if item.is_aseprite {
                return decode_aseprite_item(item, &channel_specs, max_buffer_bytes, cancel);
            }

            let mut buffers: Vec<Option<Arc<PixelBuffer>>> =
                Vec::with_capacity(channel_specs.len());
            let mut source_paths: Vec<PathBuf> = Vec::with_capacity(channel_specs.len() + 1);
            if let Some(ref sc) = item.sidecar_path {
                source_paths.push(sc.clone());
            }
            let mut primary_size: Option<Extent> = None;
            let mut auto_nine_slice: Option<[u32; 4]> = None;

            for (ch_idx, spec) in channel_specs.iter().enumerate() {
                let path_opt = item.channel_paths.get(ch_idx).and_then(|p| p.as_ref());
                match path_opt {
                    None => {
                        if ch_idx == 0 {
                            return Err(PipelineError::ChannelMismatch {
                                key: item.key.clone(),
                                channel: spec.name.clone(),
                                reason: "missing primary channel image".into(),
                            });
                        }
                        buffers.push(None);
                    }
                    Some(path) => {
                        source_paths.push(path.clone());
                        let raw_bytes = std::fs::read(path).map_err(|source| PipelineError::Io {
                            path: path.clone(),
                            source,
                        })?;

                        let dyn_img = decode_image_with_limits(
                            &raw_bytes,
                            path,
                            spec.format,
                            max_buffer_bytes,
                        )?;

                        // Preserve original primary alpha when source image carries alpha even if
                        // `spec.format` is alpha-less (e.g. `Rgb8`/`R8`/`R16`) so `grid.skip_empty`,
                        // `TrimMode::Alpha`, polygon extraction, and secondary PBR masking stay exact!
                        let decode_fmt = if ch_idx == 0 {
                            primary_decode_format(spec.format, dyn_img.color().has_alpha())
                        } else {
                            spec.format
                        };
                        let luma_to_red = ch_idx == 0
                            && matches!(spec.format, PixelFormat::R8 | PixelFormat::R16)
                            && decode_fmt != spec.format;
                        let is_normal = spec.semantic.normal_rotation().is_some();

                        // Strip `.9.png` guide border only when THIS file itself is a `.9.png` and
                        // `parse_nine_patch` is enabled; detect guides on original RGBA before Rgb8 drop!
                        let strip_this_file = item.parse_nine_patch && is_nine_patch_path(path);
                        let (buf, detected_ns) = if strip_this_file {
                            let detected = if ch_idx == 0 {
                                detect_android_nine_patch_guides(&dyn_img, path)?
                            } else {
                                None
                            };
                            let full_buf = convert_dynamic_image(
                                dyn_img,
                                decode_fmt,
                                spec.semantic.color_space(),
                                is_normal,
                                luma_to_red,
                                max_buffer_bytes,
                            )?;
                            if full_buf.width() < 3 || full_buf.height() < 3 {
                                return Err(PipelineError::Decode {
                                    path: path.clone(),
                                    reason: format!(
                                        "Android .9.png must be at least 3x3 (got {}x{})",
                                        full_buf.width(),
                                        full_buf.height()
                                    ),
                                });
                            }
                            let cropped = crop_pixel_buffer(
                                &full_buf,
                                1,
                                1,
                                Extent::new(full_buf.width() - 2, full_buf.height() - 2)?,
                                max_buffer_bytes,
                            )?;
                            (cropped, detected)
                        } else {
                            let full_buf = convert_dynamic_image(
                                dyn_img,
                                decode_fmt,
                                spec.semantic.color_space(),
                                is_normal,
                                luma_to_red,
                                max_buffer_bytes,
                            )?;
                            (full_buf, None)
                        };
                        if ch_idx == 0 && detected_ns.is_some() {
                            auto_nine_slice = detected_ns;
                        }

                        if let Some(expected) = primary_size {
                            if buf.size() != expected {
                                return Err(PipelineError::ChannelMismatch {
                                    key: item.key.clone(),
                                    channel: spec.name.clone(),
                                    reason: format!(
                                        "channel image '{}' is {}x{}, expected {}x{} to match primary",
                                        path.display(),
                                        buf.width(),
                                        buf.height(),
                                        expected.width(),
                                        expected.height()
                                    ),
                                });
                            }
                        } else {
                            primary_size = Some(buf.size());
                        }

                        buffers.push(Some(Arc::new(buf)));
                    }
                }
            }

            if let Some(ref grid) = item.grid {
                return slice_grid_item(
                    item,
                    grid,
                    &buffers,
                    &source_paths,
                    auto_nine_slice,
                    max_buffer_bytes,
                    cancel,
                );
            }

            Ok((
                vec![finalize_expanded_frame(
                    item,
                    source_paths,
                    ExpandedFrame {
                        key: item.key.clone(),
                        channels: buffers,
                        default_pivot: None,
                        default_nine_slice: auto_nine_slice,
                        default_group_label: None,
                        hash_domain: b"tex-packer-sprite-v4\0",
                    },
                )],
                Vec::new(),
            ))
        })
        .collect();

    let mut sprites = Vec::new();
    let mut animations = Vec::new();
    let mut seen_keys: HashMap<String, PathBuf> = HashMap::new();
    for res in decoded_batches {
        let (batch_sprites, batch_anims) = res?;
        for s in batch_sprites {
            if let Some(first) = seen_keys.insert(s.key.clone(), s.primary_path.clone()) {
                return Err(PipelineError::DuplicateSpriteKey {
                    key: s.key,
                    first,
                    second: s.primary_path,
                });
            }
            sprites.push(s);
        }
        animations.extend(batch_anims);
    }

    if sprites.is_empty() {
        return Err(PipelineError::NoInputsFound);
    }

    // Resolve any 32-bit hash collisions among distinct page-group labels deterministically
    // while keeping order-independent stable IDs in the collision-free common case.
    let mut distinct_labels: Vec<String> = sprites
        .iter()
        .filter_map(|s| s.page_group_label.clone())
        .collect();
    distinct_labels.sort();
    distinct_labels.dedup();
    let mut id_to_label: HashMap<u32, String> = HashMap::with_capacity(distinct_labels.len());
    let mut label_to_id: HashMap<String, u32> = HashMap::with_capacity(distinct_labels.len());
    for label in distinct_labels {
        let mut id = stable_page_group_id(&label);
        while id == 0 || id_to_label.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        id_to_label.insert(id, label.clone());
        label_to_id.insert(label, id);
    }
    for s in &mut sprites {
        if let Some(ref label) = s.page_group_label {
            s.page_group = label_to_id.get(label).copied();
        }
    }

    let mut set_hasher = blake3::Hasher::new();
    set_hasher.update(b"tex-packer-asset-set-v3\0");
    for spec in &channel_specs {
        set_hasher.update(spec.name.as_bytes());
        set_hasher.update(&[0u8, spec.format as u8]);
        set_hasher.update(&spec.default_fill);
    }
    for s in &sprites {
        set_hasher.update(s.key.as_bytes());
        set_hasher.update(&[0u8]);
        set_hasher.update(&s.content_hash);
        match (&s.page_group_label, s.page_group) {
            (Some(label), Some(pg)) => {
                set_hasher.update(&[2u8]);
                set_hasher.update(&pg.to_le_bytes());
                set_hasher.update(label.as_bytes());
                set_hasher.update(&[0u8]);
            }
            (None, Some(pg)) => {
                set_hasher.update(&[1u8]);
                set_hasher.update(&pg.to_le_bytes());
            }
            _ => {
                set_hasher.update(&[0u8]);
            }
        }
        match s.pivot {
            Some(p) => {
                set_hasher.update(&[1u8]);
                set_hasher.update(&p[0].to_bits().to_le_bytes());
                set_hasher.update(&p[1].to_bits().to_le_bytes());
            }
            None => {
                set_hasher.update(&[0u8]);
            }
        }
        match s.nine_slice {
            Some(ns) => {
                set_hasher.update(&[1u8]);
                for v in ns {
                    set_hasher.update(&v.to_le_bytes());
                }
            }
            None => {
                set_hasher.update(&[0u8]);
            }
        }
        match s.allow_rotation {
            Some(r) => {
                set_hasher.update(&[1u8, u8::from(r)]);
            }
            None => {
                set_hasher.update(&[0u8]);
            }
        }
    }
    set_hasher.update(&(animations.len() as u64).to_le_bytes());
    for anim in &animations {
        set_hasher.update(anim.name.as_bytes());
        set_hasher.update(&[0u8, anim.direction as u8]);
        set_hasher.update(&anim.repeat.unwrap_or(u32::MAX).to_le_bytes());
        set_hasher.update(&(anim.frames.len() as u64).to_le_bytes());
        for (fkey, dur) in &anim.frames {
            set_hasher.update(fkey.as_bytes());
            set_hasher.update(&[0u8]);
            set_hasher.update(&dur.to_le_bytes());
        }
    }

    let shared_disc_fp = discovered
        .first()
        .and_then(|d| d.discovery_fingerprint)
        .filter(|fp| {
            discovered
                .iter()
                .all(|d| d.discovery_fingerprint == Some(*fp))
        });

    Ok(DecodedAssetSet {
        sprites,
        channel_specs,
        input_files: all_input_files,
        animations,
        input_fingerprint: *set_hasher.finalize().as_bytes(),
        discovery_fingerprint: shared_disc_fp,
    })
}

fn hash_pixel_buffer(buf: &PixelBuffer) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"tex-packer-pxbuf-v1\0");
    h.update(&buf.width().to_le_bytes());
    h.update(&buf.height().to_le_bytes());
    h.update(&[buf.format() as u8, buf.color_space() as u8]);
    h.update(buf.bytes());
    *h.finalize().as_bytes()
}

fn is_aseprite_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ase") || e.eq_ignore_ascii_case("aseprite"))
}

fn is_nine_patch_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".9.png"))
}

fn apply_matching_rules(
    rules: &[(GlobMatcher, SpriteRule)],
    key: &str,
    pivot: &mut Option<[f32; 2]>,
    nine_slice: &mut Option<[u32; 4]>,
    allow_rotation: &mut Option<bool>,
    group_label: &mut Option<String>,
) {
    for (matcher, rule) in rules {
        if matcher.is_match(key) {
            if let Some(p) = rule.pivot {
                *pivot = Some(p);
            }
            if let Some(ns) = rule.nine_slice {
                *nine_slice = Some(ns);
            }
            if let Some(rot) = rule.allow_rotation {
                *allow_rotation = Some(rot);
            }
            if let Some(ref pg) = rule.page_group {
                // Unified `explicit:` namespace shared between rules and sidecars.
                *group_label = Some(format!("explicit:{pg}"));
            }
        }
    }
}

fn apply_sidecar_overrides(
    sidecar: &SpriteSidecar,
    pivot: &mut Option<[f32; 2]>,
    nine_slice: &mut Option<[u32; 4]>,
    allow_rotation: &mut Option<bool>,
    group_label: &mut Option<String>,
) {
    if let Some(p) = sidecar.pivot {
        *pivot = Some(p);
    }
    if let Some(ns) = sidecar.nine_slice {
        *nine_slice = Some(ns);
    }
    if let Some(rot) = sidecar.allow_rotation {
        *allow_rotation = Some(rot);
    }
    if let Some(ref pg) = sidecar.page_group {
        *group_label = Some(format!("explicit:{pg}"));
    }
}

/// Unified Stage-2 frame representation produced by single-image/9-patch, grid-sheet, and
/// Aseprite expanders before shared hashing, metadata resolution, and `DecodedSprite` assembly.
struct ExpandedFrame {
    key: String,
    channels: Vec<Option<Arc<PixelBuffer>>>,
    default_pivot: Option<[f32; 2]>,
    default_nine_slice: Option<[u32; 4]>,
    default_group_label: Option<String>,
    hash_domain: &'static [u8],
}

/// Shared finalizer computing per-channel hashes, content hash, declaration-order rule/sidecar
/// metadata precedence, and deterministic co-page group ID identically across all source types.
fn finalize_expanded_frame(
    item: &DiscoveredSprite,
    source_paths: Vec<PathBuf>,
    frame: ExpandedFrame,
) -> DecodedSprite {
    let mut pivot = frame.default_pivot;
    let mut nine_slice = frame.default_nine_slice;
    let mut allow_rotation = None;
    let mut group_label = item
        .base_page_group_label
        .clone()
        .or(frame.default_group_label);

    // Evaluate all `[[sprite_rules]]` in ONE exact declaration-order pass matching either the
    // base sprite key or expanded frame key (so earlier wildcards never override later specific rules).
    for (matcher, rule) in item.sprite_rules.iter() {
        if matcher.is_match(&item.key) || (frame.key != item.key && matcher.is_match(&frame.key)) {
            if let Some(p) = rule.pivot {
                pivot = Some(p);
            }
            if let Some(ns) = rule.nine_slice {
                nine_slice = Some(ns);
            }
            if let Some(rot) = rule.allow_rotation {
                allow_rotation = Some(rot);
            }
            if let Some(ref pg) = rule.page_group {
                group_label = Some(format!("explicit:{pg}"));
            }
        }
    }

    apply_sidecar_overrides(
        &item.sidecar_overrides,
        &mut pivot,
        &mut nine_slice,
        &mut allow_rotation,
        &mut group_label,
    );
    let page_group = group_label.as_deref().map(stable_page_group_id);

    let mut h = blake3::Hasher::new();
    h.update(frame.hash_domain);
    h.update(frame.key.as_bytes());
    h.update(&[0u8]);

    let mut channel_hashes = Vec::with_capacity(frame.channels.len());
    for buf_opt in &frame.channels {
        match buf_opt {
            Some(buf) => {
                let ch_hash = hash_pixel_buffer(buf);
                h.update(&[1u8]);
                h.update(&ch_hash);
                channel_hashes.push(Some(ch_hash));
            }
            None => {
                h.update(&[0u8]);
                channel_hashes.push(None);
            }
        }
    }

    DecodedSprite {
        key: frame.key,
        primary_path: item.primary_path.clone(),
        source_paths,
        content_hash: *h.finalize().as_bytes(),
        channel_hashes,
        channels: frame.channels,
        page_group,
        page_group_label: group_label,
        pivot,
        nine_slice,
        allow_rotation,
    }
}

fn decode_aseprite_item(
    item: &DiscoveredSprite,
    channel_specs: &[ChannelSpec],
    max_buffer_bytes: usize,
    cancel: Option<&AtomicBool>,
) -> Result<(Vec<DecodedSprite>, Vec<DiscoveredAnimation>)> {
    let raw_bytes = std::fs::read(&item.primary_path).map_err(|source| PipelineError::Io {
        path: item.primary_path.clone(),
        source,
    })?;
    let doc = parse_aseprite(&raw_bytes, &item.primary_path, max_buffer_bytes)?;

    let mut source_paths = vec![item.primary_path.clone()];
    if let Some(ref sc) = item.sidecar_path {
        source_paths.push(sc.clone());
    }
    let frame_count = doc.frames.len();
    let expected_size = Extent::new(doc.width, doc.height)?;

    // Decode any paired secondary channels (`.ase`/`.aseprite` with matching frame count, or
    // raster images for single-frame Aseprite documents; reject ambiguous multi-frame raster pairs).
    let mut secondary_frames: Vec<Option<Vec<Arc<PixelBuffer>>>> = vec![None; channel_specs.len()];
    for (ch_idx, spec) in channel_specs.iter().enumerate().skip(1) {
        let Some(sec_path) = item.channel_paths.get(ch_idx).and_then(|p| p.as_ref()) else {
            continue;
        };
        source_paths.push(sec_path.clone());
        let sec_raw = std::fs::read(sec_path).map_err(|source| PipelineError::Io {
            path: sec_path.clone(),
            source,
        })?;
        if is_aseprite_path(sec_path) {
            let sec_doc = parse_aseprite(&sec_raw, sec_path, max_buffer_bytes)?;
            if sec_doc.frames.len() != frame_count {
                return Err(PipelineError::ChannelMismatch {
                    key: item.key.clone(),
                    channel: spec.name.clone(),
                    reason: format!(
                        "secondary Aseprite '{}' has {} frame(s), expected {frame_count} to match primary",
                        sec_path.display(),
                        sec_doc.frames.len()
                    ),
                });
            }
            if sec_doc.width != doc.width || sec_doc.height != doc.height {
                return Err(PipelineError::ChannelMismatch {
                    key: item.key.clone(),
                    channel: spec.name.clone(),
                    reason: format!(
                        "secondary Aseprite '{}' is {}x{}, expected {}x{}",
                        sec_path.display(),
                        sec_doc.width,
                        sec_doc.height,
                        doc.width,
                        doc.height
                    ),
                });
            }
            let is_normal = spec.semantic.normal_rotation().is_some();
            let mut bufs = Vec::with_capacity(frame_count);
            for (f_idx, f) in sec_doc.frames.into_iter().enumerate() {
                if (f_idx & 31) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(PipelineError::Cancelled);
                }
                let converted = if spec.format == PixelFormat::Rgba8 {
                    f.buffer
                } else {
                    let dyn_img = image::DynamicImage::ImageRgba8(f.buffer.to_rgba_image());
                    convert_dynamic_image(
                        dyn_img,
                        spec.format,
                        spec.semantic.color_space(),
                        is_normal,
                        false,
                        max_buffer_bytes,
                    )?
                };
                bufs.push(Arc::new(converted));
            }
            secondary_frames[ch_idx] = Some(bufs);
        } else if frame_count == 1 {
            let dyn_img =
                decode_image_with_limits(&sec_raw, sec_path, spec.format, max_buffer_bytes)?;
            let buf = convert_dynamic_image(
                dyn_img,
                spec.format,
                spec.semantic.color_space(),
                spec.semantic.normal_rotation().is_some(),
                false,
                max_buffer_bytes,
            )?;
            if buf.size() != expected_size {
                return Err(PipelineError::ChannelMismatch {
                    key: item.key.clone(),
                    channel: spec.name.clone(),
                    reason: format!(
                        "secondary image '{}' is {}x{}, expected {}x{} to match Aseprite primary",
                        sec_path.display(),
                        buf.width(),
                        buf.height(),
                        expected_size.width(),
                        expected_size.height()
                    ),
                });
            }
            secondary_frames[ch_idx] = Some(vec![Arc::new(buf)]);
        } else {
            return Err(PipelineError::ChannelMismatch {
                key: item.key.clone(),
                channel: spec.name.clone(),
                reason: format!(
                    "multi-frame Aseprite '{}' ({frame_count} frames) cannot pair with single-frame secondary image '{}'; provide a matching {frame_count}-frame .ase/.aseprite file",
                    item.primary_path.display(),
                    sec_path.display()
                ),
            });
        }
    }

    let default_group =
        (frame_count > 1 && item.group_animations).then(|| format!("aseprite:{}", item.key));
    let durations: Vec<u32> = doc.frames.iter().map(|f| f.duration_ms).collect();
    let tags = doc.tags;

    let mut frame_keys = Vec::with_capacity(frame_count);
    let mut sprites = Vec::with_capacity(frame_count);
    for (idx, frame) in doc.frames.into_iter().enumerate() {
        if (idx & 31) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(PipelineError::Cancelled);
        }
        let fkey = if frame_count == 1 {
            item.key.clone()
        } else {
            format!("{}_{idx}", item.key)
        };

        let primary_spec = &channel_specs[0];
        let decode_fmt = primary_decode_format(primary_spec.format, true);
        let luma_to_red = matches!(primary_spec.format, PixelFormat::R8 | PixelFormat::R16)
            && decode_fmt != primary_spec.format;
        let primary_buf = if decode_fmt == PixelFormat::Rgba8 && !luma_to_red {
            frame.buffer
        } else {
            let dyn_img = image::DynamicImage::ImageRgba8(frame.buffer.to_rgba_image());
            convert_dynamic_image(
                dyn_img,
                decode_fmt,
                primary_spec.semantic.color_space(),
                primary_spec.semantic.normal_rotation().is_some(),
                luma_to_red,
                max_buffer_bytes,
            )?
        };

        let mut channels = vec![None; channel_specs.len()];
        channels[0] = Some(Arc::new(primary_buf));
        for ch_idx in 1..channel_specs.len() {
            if let Some(ref per_frame) = secondary_frames[ch_idx] {
                channels[ch_idx] = Some(Arc::clone(&per_frame[idx]));
            }
        }

        frame_keys.push(fkey.clone());
        sprites.push(finalize_expanded_frame(
            item,
            source_paths.clone(),
            ExpandedFrame {
                key: fkey,
                channels,
                default_pivot: frame.pivot,
                default_nine_slice: frame.nine_slice,
                default_group_label: default_group.clone(),
                hash_domain: b"tex-packer-ase-frame-v2\0",
            },
        ));
    }

    let mut anims = Vec::new();
    if !tags.is_empty() {
        let mut total_refs = 0usize;
        for tag in &tags {
            let tag_len = tag
                .to_frame
                .saturating_sub(tag.from_frame)
                .saturating_add(1);
            total_refs = total_refs.saturating_add(tag_len);
            if total_refs > MAX_ANIMATION_FRAME_REFS {
                return Err(PipelineError::Decode {
                    path: item.primary_path.clone(),
                    reason: format!(
                        "Aseprite animation tag frame references ({total_refs}) exceed safety cap ({MAX_ANIMATION_FRAME_REFS})"
                    ),
                });
            }
            let clip_name = if tags.len() == 1 && tag.name == item.key {
                tag.name.clone()
            } else {
                format!("{}/{}", item.key, tag.name)
            };
            let frames: Vec<(String, u32)> = (tag.from_frame..=tag.to_frame)
                .map(|i| (frame_keys[i].clone(), durations[i]))
                .collect();
            anims.push(DiscoveredAnimation {
                name: clip_name,
                frames,
                direction: tag.direction,
                repeat: tag.repeat,
            });
        }
    } else if frame_count > 1 {
        let frames: Vec<(String, u32)> = durations
            .iter()
            .enumerate()
            .map(|(i, &dur)| (frame_keys[i].clone(), dur))
            .collect();
        anims.push(DiscoveredAnimation {
            name: item.key.clone(),
            frames,
            direction: AnimationDirection::Forward,
            repeat: None,
        });
    }

    Ok((sprites, anims))
}

fn slice_grid_item(
    item: &DiscoveredSprite,
    grid: &GridSliceConfig,
    full_channels: &[Option<Arc<PixelBuffer>>],
    source_paths: &[PathBuf],
    default_nine_slice: Option<[u32; 4]>,
    max_buffer_bytes: usize,
    cancel: Option<&AtomicBool>,
) -> Result<(Vec<DecodedSprite>, Vec<DiscoveredAnimation>)> {
    let primary = full_channels[0]
        .as_ref()
        .ok_or_else(|| PipelineError::ChannelMismatch {
            key: item.key.clone(),
            channel: "primary".into(),
            reason: "missing primary image for grid slicing".into(),
        })?;
    let pw = primary.width();
    let ph = primary.height();
    let tw = grid.tile_width;
    let th = grid.tile_height;
    let step_x = tw.saturating_add(grid.spacing);
    let step_y = th.saturating_add(grid.spacing);
    if step_x == 0
        || step_y == 0
        || pw < grid.margin.saturating_add(tw)
        || ph < grid.margin.saturating_add(th)
    {
        return Err(PipelineError::Decode {
            path: item.primary_path.clone(),
            reason: format!(
                "grid {}x{} (margin {}) does not fit image {}x{}",
                tw, th, grid.margin, pw, ph
            ),
        });
    }

    let cols = ((pw - grid.margin - tw) / step_x) as usize + 1;
    let rows = ((ph - grid.margin - th) / step_y) as usize + 1;
    let max_candidate_tiles = cols
        .checked_mul(rows)
        .ok_or_else(|| PipelineError::Decode {
            path: item.primary_path.clone(),
            reason: "grid candidate tile count overflow".into(),
        })?;
    if !grid.skip_empty && max_candidate_tiles > MAX_EXPANDED_SPRITES_PER_SOURCE {
        return Err(PipelineError::Decode {
            path: item.primary_path.clone(),
            reason: format!(
                "grid slicing produces {max_candidate_tiles} tiles exceeding safety cap ({MAX_EXPANDED_SPRITES_PER_SOURCE})"
            ),
        });
    }

    let default_group = item.group_animations.then(|| format!("sheet:{}", item.key));

    let mut sprites = Vec::new();
    let mut anim_frames = Vec::new();
    let mut tile_idx = 0usize;
    let mut cumulative_tile_bytes: u128 = 0;
    let tile_budget = (max_buffer_bytes as u128).saturating_mul(4);
    let tile_ext = Extent::new(tw, th)?;

    let mut y = grid.margin;
    while y.saturating_add(th) <= ph {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(PipelineError::Cancelled);
        }
        let mut x = grid.margin;
        while x.saturating_add(tw) <= pw {
            let pview = primary.as_view();
            let mut is_empty = grid.skip_empty && pview.format().has_alpha();
            if is_empty {
                'scan: for dy in 0..th {
                    for dx in 0..tw {
                        if pview.alpha_exceeds_threshold(x + dx, y + dy, 0) {
                            is_empty = false;
                            break 'scan;
                        }
                    }
                }
            }
            if !is_empty {
                if tile_idx >= MAX_EXPANDED_SPRITES_PER_SOURCE {
                    return Err(PipelineError::Decode {
                        path: item.primary_path.clone(),
                        reason: format!(
                            "grid slicing exceeded safety cap of {MAX_EXPANDED_SPRITES_PER_SOURCE} non-empty tiles"
                        ),
                    });
                }
                let key = format!("{}_{tile_idx}", item.key);
                let mut ch_tiles = Vec::with_capacity(full_channels.len());
                for buf_opt in full_channels {
                    match buf_opt {
                        None => ch_tiles.push(None),
                        Some(buf) => {
                            let tile_bytes = (tw as u128)
                                * (th as u128)
                                * (buf.format().bytes_per_pixel() as u128);
                            cumulative_tile_bytes =
                                cumulative_tile_bytes.saturating_add(tile_bytes);
                            if cumulative_tile_bytes > tile_budget {
                                return Err(
                                    tex_packer_core::TexPackerError::AllocationLimitExceeded {
                                        requested: cumulative_tile_bytes,
                                        limit: max_buffer_bytes,
                                    }
                                    .into(),
                                );
                            }
                            let cropped = crop_pixel_buffer(buf, x, y, tile_ext, max_buffer_bytes)?;
                            ch_tiles.push(Some(Arc::new(cropped)));
                        }
                    }
                }

                if let Some(fps) = grid.animation_fps {
                    let fps = fps.max(1) as u64;
                    let i = tile_idx as u64;
                    let start_ms = (i * 1000) / fps;
                    let end_ms = ((i + 1) * 1000) / fps;
                    let dur_ms = (end_ms.saturating_sub(start_ms) as u32).max(1);
                    anim_frames.push((key.clone(), dur_ms));
                }

                sprites.push(finalize_expanded_frame(
                    item,
                    source_paths.to_vec(),
                    ExpandedFrame {
                        key,
                        channels: ch_tiles,
                        default_pivot: None,
                        default_nine_slice,
                        default_group_label: default_group.clone(),
                        hash_domain: b"tex-packer-grid-tile-v3\0",
                    },
                ));
                tile_idx += 1;
            }
            x = x.saturating_add(step_x);
        }
        y = y.saturating_add(step_y);
    }

    let mut anims = Vec::new();
    if !anim_frames.is_empty() {
        anims.push(DiscoveredAnimation {
            name: item.key.clone(),
            frames: anim_frames,
            direction: AnimationDirection::Forward,
            repeat: None,
        });
    }
    Ok((sprites, anims))
}

/// Detects Android `.9.png` 1px black stretch guides directly on the decoded RGBA image
/// (BEFORE any `Rgb8` channel conversion drops alpha!), rejecting multiple disjoint guide runs
/// that cannot be losslessly represented as a single `[left, top, right, bottom]` 9-slice inset.
fn detect_android_nine_patch_guides(
    img: &image::DynamicImage,
    path: &Path,
) -> Result<Option<[u32; 4]>> {
    let rgba = img.to_rgba8();
    let w = rgba.width();
    let h = rgba.height();
    if w < 3 || h < 3 {
        return Err(PipelineError::Decode {
            path: path.to_path_buf(),
            reason: format!("Android .9.png must be at least 3x3 (got {w}x{h})"),
        });
    }
    let inner_w = w - 2;
    let inner_h = h - 2;
    let is_black_guide = |x: u32, y: u32| -> bool {
        let p = rgba.get_pixel(x, y).0;
        p[3] >= 128 && p[0] < 32 && p[1] < 32 && p[2] < 32
    };

    let scan_single_run = |len: u32,
                           check: &dyn Fn(u32) -> bool,
                           edge: &str|
     -> Result<Option<(u32, u32)>> {
        let mut first = None;
        let mut last = None;
        let mut in_run = false;
        let mut run_count = 0usize;
        for i in 0..len {
            if check(i) {
                if !in_run {
                    run_count += 1;
                    if run_count > 1 {
                        return Err(PipelineError::Decode {
                            path: path.to_path_buf(),
                            reason: format!(
                                "Android .9.png {edge} edge has multiple disjoint stretch segments; tex-packer nine_slice supports a single contiguous stretch region"
                            ),
                        });
                    }
                    in_run = true;
                    first = Some(i);
                }
                last = Some(i);
            } else {
                in_run = false;
            }
        }
        Ok(first.zip(last))
    };

    let h_run = scan_single_run(inner_w, &|i| is_black_guide(i + 1, 0), "top")?;
    let v_run = scan_single_run(inner_h, &|i| is_black_guide(0, i + 1), "left")?;

    Ok(match (h_run, v_run) {
        (Some((x0, x1)), Some((y0, y1))) => Some([
            x0,
            y0,
            inner_w.saturating_sub(x1 + 1),
            inner_h.saturating_sub(y1 + 1),
        ]),
        _ => None,
    })
}

fn crop_pixel_buffer(
    buf: &PixelBuffer,
    x: u32,
    y: u32,
    size: Extent,
    max_buffer_bytes: usize,
) -> Result<PixelBuffer> {
    let mut dst = PixelBuffer::new_zeroed(size, buf.format(), buf.color_space(), max_buffer_bytes)?;
    let bpp = buf.format().bytes_per_pixel();
    let row_len = size.width() as usize * bpp;
    let src_x_off = x as usize * bpp;
    let view = buf.as_view();
    for dy in 0..size.height() {
        let srow = view.row(y + dy);
        let drow = dst.row_mut(dy);
        drow.copy_from_slice(&srow[src_x_off..src_x_off + row_len]);
    }
    Ok(dst)
}

fn decode_image_with_limits(
    raw_bytes: &[u8],
    path: &Path,
    target_format: PixelFormat,
    max_buffer_bytes: usize,
) -> Result<image::DynamicImage> {
    // 1. Try content-based format sniffing first; fall back to file extension for formats like TGA
    //    which have no magic header bytes.
    let guessed = image::ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|err| PipelineError::Decode {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    let format = guessed
        .format()
        .or_else(|| image::ImageFormat::from_path(path).ok())
        .ok_or_else(|| PipelineError::Decode {
            path: path.to_path_buf(),
            reason: "unable to determine image format".into(),
        })?;

    // 2. Check dimensions BEFORE allocating full decoded pixel buffers!
    let mut dim_reader = image::ImageReader::with_format(Cursor::new(raw_bytes), format);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(max_buffer_bytes.saturating_mul(2) as u64);
    dim_reader.limits(limits);

    let (w, h) = dim_reader
        .into_dimensions()
        .map_err(|err| PipelineError::Decode {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    let requested = (w as u128) * (h as u128) * (target_format.bytes_per_pixel() as u128);
    if requested > max_buffer_bytes as u128 {
        return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
            requested,
            limit: max_buffer_bytes,
        }
        .into());
    }

    // 3. Decode with explicit format and memory limits.
    let mut dec_reader = image::ImageReader::with_format(Cursor::new(raw_bytes), format);
    let mut dec_limits = image::Limits::default();
    dec_limits.max_alloc = Some(max_buffer_bytes.saturating_mul(2) as u64);
    dec_reader.limits(dec_limits);
    dec_reader.decode().map_err(|err| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: err.to_string(),
    })
}

#[inline]
fn primary_decode_format(target: PixelFormat, source_has_alpha: bool) -> PixelFormat {
    if !source_has_alpha || target.has_alpha() {
        return target;
    }
    match target {
        PixelFormat::R16 => PixelFormat::Rgba16,
        PixelFormat::R8 | PixelFormat::Rg8 | PixelFormat::Rgb8 => PixelFormat::Rgba8,
        other => other,
    }
}

fn convert_dynamic_image(
    img: image::DynamicImage,
    format: PixelFormat,
    color_space: ColorSpace,
    is_tangent_normal: bool,
    luma_to_red: bool,
    max_buffer_bytes: usize,
) -> Result<PixelBuffer> {
    let extent = Extent::new(img.width(), img.height())?;
    let expected =
        (extent.width() as u128) * (extent.height() as u128) * (format.bytes_per_pixel() as u128);
    if expected > max_buffer_bytes as u128 {
        return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
            requested: expected,
            limit: max_buffer_bytes,
        }
        .into());
    }

    // When targeting single-channel R8/R16 while retaining source alpha in an intermediate
    // RGBA8/RGBA16 buffer, compute the exact same Rec.601 luminance used by `to_luma8`/`to_luma16`
    // and store it in R so RGB and opaque-RGBA inputs produce bit-identical R8/R16 outputs.
    if luma_to_red {
        match format {
            PixelFormat::Rgba8 => {
                let la = img.to_luma_alpha8();
                let raw = la.as_raw();
                let mut out =
                    Vec::with_capacity((extent.width() as usize) * (extent.height() as usize) * 4);
                for px in raw.as_chunks::<2>().0 {
                    out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
                return Ok(PixelBuffer::from_raw(extent, format, color_space, out)?);
            }
            PixelFormat::Rgba16 => {
                let la = img.to_luma_alpha16();
                let raw = la.as_raw();
                let mut out =
                    Vec::with_capacity((extent.width() as usize) * (extent.height() as usize) * 8);
                for px in raw.as_chunks::<2>().0 {
                    let l = px[0].to_le_bytes();
                    let a = px[1].to_le_bytes();
                    out.extend_from_slice(&l);
                    out.extend_from_slice(&l);
                    out.extend_from_slice(&l);
                    out.extend_from_slice(&a);
                }
                return Ok(PixelBuffer::from_raw(extent, format, color_space, out)?);
            }
            _ => {}
        }
    }

    // Preserve exact 128 (8-bit) / 32768 (16-bit) / 0.5 (16F) flat-normal centers when
    // decoding tangent-space normal maps across bit depths!
    if is_tangent_normal {
        let native = PixelBuffer::from_dynamic_image(&img, ColorSpace::Linear)?;
        let src_fmt = native.format();
        let bit_depth_changes = src_fmt.is_high_precision() != format.is_high_precision()
            || src_fmt.is_float() != format.is_float();
        if bit_depth_changes {
            let mut dst = PixelBuffer::new_zeroed(extent, format, color_space, max_buffer_bytes)?;
            let view = native.as_view();
            for y in 0..extent.height() {
                let drow = dst.row_mut(y);
                for x in 0..extent.width() {
                    let px = view.pixel_rgba_f32(x, y);
                    let n = decode_normal_pixel_f32(px, src_fmt);
                    let enc = encode_normal_pixel_f32(n, px[3], format);
                    format.write_pixel_rgba_f32(drow, x as usize, enc);
                }
            }
            return Ok(dst);
        }
    }

    let bytes: Vec<u8> = match format {
        PixelFormat::Rgba8 => img.to_rgba8().into_raw(),
        PixelFormat::Rgb8 => img.to_rgb8().into_raw(),
        PixelFormat::Rg8 => {
            let rgb = img.to_rgb8();
            let raw = rgb.as_raw();
            let mut rg =
                Vec::with_capacity((extent.width() as usize) * (extent.height() as usize) * 2);
            for px in raw.as_chunks::<3>().0 {
                rg.push(px[0]);
                rg.push(px[1]);
            }
            rg
        }
        PixelFormat::Bgra8 => {
            let mut raw = img.to_rgba8().into_raw();
            for px in raw.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
            raw
        }
        PixelFormat::R8 => img.to_luma8().into_raw(),
        PixelFormat::R16 => {
            let luma16 = img.to_luma16();
            let mut out = Vec::with_capacity(luma16.as_raw().len() * 2);
            for &v in luma16.as_raw() {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out
        }
        PixelFormat::Rgba16 => {
            let rgba16 = img.to_rgba16();
            let mut out = Vec::with_capacity(rgba16.as_raw().len() * 2);
            for &v in rgba16.as_raw() {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out
        }
        PixelFormat::Rgba16F => {
            let rgba32f = img.to_rgba32f();
            let mut out = Vec::with_capacity(rgba32f.as_raw().len() * 2);
            for &v in rgba32f.as_raw() {
                out.extend_from_slice(&f32_to_f16(v).to_le_bytes());
            }
            out
        }
    };

    Ok(PixelBuffer::from_raw(extent, format, color_space, bytes)?)
}

fn build_glob_set(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let glob = Glob::new(pat).map_err(|err| PipelineError::Glob {
            pattern: pat.clone(),
            reason: err.to_string(),
        })?;
        builder.add(glob);
    }
    builder.build().map_err(|err| PipelineError::Glob {
        pattern: patterns.join(","),
        reason: err.to_string(),
    })
}

/// Exhaustive partition of matched source files into primary sprites and secondary-channel
/// candidates, preserving all normalized-stem collisions (`Vec<&PathBuf>`) so no file can
/// silently vanish from discovery or input-overwrite protection.
struct SourceFilePartition<'a> {
    primaries: Vec<&'a PathBuf>,
    secondary_candidates: HashSet<&'a PathBuf>,
    dir_stem_to_paths: HashMap<(PathBuf, String), Vec<&'a PathBuf>>,
    parse_nine_patch: bool,
}

impl<'a> SourceFilePartition<'a> {
    fn build(
        matched_files: &'a [PathBuf],
        secondary_channels: &[(usize, &str)],
        parse_nine_patch: bool,
    ) -> Self {
        let mut dir_stem_to_paths: HashMap<(PathBuf, String), Vec<&'a PathBuf>> = HashMap::new();
        for path in matched_files {
            if let (Some(parent), Some(stem)) =
                (path.parent(), normalized_stem(path, parse_nine_patch))
            {
                dir_stem_to_paths
                    .entry((parent.to_path_buf(), stem))
                    .or_default()
                    .push(path);
            }
        }

        let mut primaries: Vec<&'a PathBuf> = Vec::with_capacity(matched_files.len());
        let mut secondary_candidates: HashSet<&'a PathBuf> = HashSet::new();
        if !secondary_channels.is_empty() {
            let is_direct_secondary = |parent: &Path, stem: &str| -> bool {
                secondary_channels.iter().any(|&(_, suffix)| {
                    stem.strip_suffix(suffix)
                        .filter(|b| !b.is_empty())
                        .is_some_and(|base| {
                            dir_stem_to_paths
                                .contains_key(&(parent.to_path_buf(), base.to_string()))
                        })
                })
            };
            for path in matched_files {
                let mut is_sec = false;
                if let (Some(parent), Some(stem)) =
                    (path.parent(), normalized_stem(path, parse_nine_patch))
                {
                    for &(_, suffix) in secondary_channels {
                        if let Some(base_stem) = stem.strip_suffix(suffix)
                            && !base_stem.is_empty()
                            && dir_stem_to_paths
                                .contains_key(&(parent.to_path_buf(), base_stem.to_string()))
                            && !is_direct_secondary(parent, base_stem)
                        {
                            is_sec = true;
                            break;
                        }
                    }
                }
                if is_sec {
                    secondary_candidates.insert(path);
                } else {
                    primaries.push(path);
                }
            }
        } else {
            primaries.extend(matched_files.iter());
        }

        Self {
            primaries,
            secondary_candidates,
            dir_stem_to_paths,
            parse_nine_patch,
        }
    }

    #[inline]
    fn primaries(&self) -> &[&'a PathBuf] {
        &self.primaries
    }

    fn resolve_secondary(
        &self,
        primary_path: &Path,
        key: &str,
        channel_name: &str,
        suffix: &str,
    ) -> Result<Option<&'a PathBuf>> {
        let (Some(parent), Some(stem_str)) = (
            primary_path.parent(),
            normalized_stem(primary_path, self.parse_nine_patch),
        ) else {
            return Ok(None);
        };
        let target_stem = format!("{stem_str}{suffix}");
        let Some(cands) = self
            .dir_stem_to_paths
            .get(&(parent.to_path_buf(), target_stem))
        else {
            return Ok(None);
        };
        let matched_sec: Vec<&'a PathBuf> = cands
            .iter()
            .copied()
            .filter(|p| self.secondary_candidates.contains(p))
            .collect();
        if matched_sec.len() > 1 {
            let names: Vec<String> = matched_sec
                .iter()
                .map(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.display().to_string())
                })
                .collect();
            return Err(PipelineError::ChannelMismatch {
                key: key.to_string(),
                channel: channel_name.to_string(),
                reason: format!(
                    "ambiguous secondary channel candidates for '{}' (suffix '{}'): [{}]; remove duplicate or exclude one via `exclude` globs",
                    key,
                    suffix,
                    names.join(", ")
                ),
            });
        }
        Ok(matched_sec.first().copied())
    }

    fn verify_conservation(
        matched_files: &[PathBuf],
        assigned_keys: &HashSet<String>,
    ) -> Result<()> {
        for file in matched_files {
            if !assigned_keys.contains(&normalize_path_key(file)) {
                return Err(PipelineError::InvalidManifest {
                    reason: format!(
                        "internal discovery invariant violation: matched source file '{}' was not assigned to any sprite or secondary channel",
                        file.display()
                    ),
                });
            }
        }
        Ok(())
    }
}

/// Strips `.9` from `*.9.png` stems when `parse_nine_patch` is enabled so `panel.9.png`
/// pairs cleanly with both `panel_n.9.png` and already-stripped `panel_n.png`.
fn normalized_stem(path: &Path, parse_nine_patch: bool) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy().into_owned();
    if parse_nine_patch && is_nine_patch_path(path) {
        Some(stem.strip_suffix(".9").unwrap_or(&stem).to_string())
    } else {
        Some(stem)
    }
}

fn compute_sprite_key(source: &SourceSection, root: &Path, path: &Path) -> Result<String> {
    let base_key = match source.key_mode {
        KeyMode::RelativePath => normalize_rel_path(root, path),
        KeyMode::RelativeStem => {
            let rel = normalize_rel_path(root, path);
            strip_extension_str(&rel).to_string()
        }
        KeyMode::FileStem => path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| normalize_rel_path(root, path)),
    };
    let full = match source.key_prefix.as_deref() {
        Some(prefix) if !prefix.is_empty() => {
            let p = prefix.trim_end_matches('/');
            format!("{p}/{base_key}")
        }
        _ => base_key,
    };
    if full.is_empty() {
        return Err(PipelineError::InvalidManifest {
            reason: format!("derived empty sprite key for '{}'", path.display()),
        });
    }
    Ok(full)
}

fn strip_extension_str(path: &str) -> &str {
    let last_slash = path.rfind('/');
    let last_dot = path.rfind('.');
    match (last_slash, last_dot) {
        (Some(s), Some(d)) if d > s + 1 => &path[..d],
        (None, Some(d)) if d > 0 => &path[..d],
        _ => path,
    }
}
