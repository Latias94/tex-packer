use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use globset::{Glob, GlobSet, GlobSetBuilder};
use rayon::prelude::*;
use tex_packer_core::{ChannelSpec, ColorSpace, Extent, PixelBuffer, PixelFormat, SpriteInput};
use walkdir::WalkDir;

use crate::error::{PipelineError, Result};
use crate::manifest::{ChannelConfig, KeyMode, PageGroupMode, ProjectManifest, SourceSection};

/// One discovered sprite on disk (primary image + optional matched secondary channels).
#[derive(Debug, Clone)]
pub struct DiscoveredSprite {
    pub key: String,
    pub primary_path: PathBuf,
    pub channel_paths: Vec<Option<PathBuf>>,
    pub page_group: Option<u32>,
    /// Canonical order-independent group label used to derive [`Self::page_group`] and
    /// invalidate layout caches when grouping semantics change.
    pub page_group_label: Option<String>,
    /// Discovery fingerprint of the manifest/base_dir that produced this item.
    pub discovery_fingerprint: Option<[u8; 32]>,
}

/// One decoded sprite with `Arc`-shared pixel buffers (zero pixel cloning across GUI repacks).
#[derive(Debug, Clone)]
pub struct DecodedSprite {
    pub key: String,
    pub primary_path: PathBuf,
    /// All disk paths read for this sprite across primary + secondary channels (used for overwrite safety).
    pub source_paths: Vec<PathBuf>,
    /// BLAKE3 fingerprint of primary + all paired channel files and their decoded dimensions/formats.
    ///
    /// Strictly reflects pixel/file content (independent of co-page grouping) so incremental
    /// builds preserve UV stability when unrelated directories or groups are added.
    pub content_hash: [u8; 32],
    /// Aligned 1:1 with `DecodedAssetSet::channel_specs`; `channels[0]` is always `Some`.
    pub channels: Vec<Option<Arc<PixelBuffer>>>,
    /// Optional deterministic co-page affinity group ID.
    pub page_group: Option<u32>,
    /// Canonical order-independent co-page group label, if grouped.
    pub page_group_label: Option<String>,
}

/// Deterministically sorted, decoded sprite collection ready for zero-copy `Atlas::prepare`.
#[derive(Debug, Clone)]
pub struct DecodedAssetSet {
    pub sprites: Vec<DecodedSprite>,
    pub channel_specs: Vec<ChannelSpec>,
    /// BLAKE3 hash covering all sprite keys, per-sprite content hashes, co-page labels, and channel specs.
    pub input_fingerprint: [u8; 32],
    /// Optional BLAKE3 fingerprint of the discovery inputs (`sources`, `channels`, `base_dir`,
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
        h.update(&[src.key_mode as u8, src.page_group_mode as u8]);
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
    pub fn as_sprite_inputs(&self) -> Vec<SpriteInput<'_>> {
        self.sprites
            .iter()
            .map(|sprite| {
                let mut input = SpriteInput::multi(sprite.key.clone());
                if let Some(pg) = sprite.page_group {
                    input = input.page_group(pg);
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
/// Guarantees:
/// - Automatically prunes nested `output.dir` and `build.cache_dir` subdirectories so repeated builds
///   never re-ingest their own previously exported atlas images.
/// - Applies `include` and `exclude` globs BEFORE pairing secondary channels, and only treats a
///   suffixed file as a secondary channel when its matching primary sprite exists in the same
///   directory (orphan suffixed files stay primary sprites; non-matching/excluded files are ignored).
/// - Fails loudly on any traversal error or duplicate sprite key.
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

        // Index ONLY include-matched, non-excluded files by `(parent_dir, stem)`.
        let mut dir_stem_to_paths: HashMap<(PathBuf, String), Vec<PathBuf>> = HashMap::new();
        for path in &matched_files {
            if let (Some(parent), Some(stem)) = (path.parent(), path.file_stem()) {
                dir_stem_to_paths
                    .entry((parent.to_path_buf(), stem.to_string_lossy().into_owned()))
                    .or_default()
                    .push(path.clone());
            }
        }

        // Only classify a suffixed file as secondary if its corresponding base primary exists in the same dir!
        let mut paired_secondary_files: HashSet<PathBuf> = HashSet::new();
        if !secondary_channels.is_empty() {
            for path in &matched_files {
                let Some(parent) = path.parent() else {
                    continue;
                };
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                for &(_, suffix) in &secondary_channels {
                    if let Some(base_stem) = stem.strip_suffix(suffix)
                        && !base_stem.is_empty()
                        && dir_stem_to_paths
                            .contains_key(&(parent.to_path_buf(), base_stem.to_string()))
                    {
                        paired_secondary_files.insert(path.clone());
                        break;
                    }
                }
            }
        }

        for path in &matched_files {
            if paired_secondary_files.contains(path) {
                continue;
            }

            let key = compute_sprite_key(source, &root, path)?;
            if let Some(existing) = by_key.get(&key) {
                return Err(PipelineError::DuplicateSpriteKey {
                    key,
                    first: existing.primary_path.clone(),
                    second: path.clone(),
                });
            }

            let mut channel_paths = vec![None; channel_count];
            channel_paths[0] = Some(path.clone());

            if !secondary_channels.is_empty()
                && let (Some(parent), Some(stem)) = (path.parent(), path.file_stem())
            {
                let stem_str = stem.to_string_lossy();
                let primary_ext = path.extension().and_then(|e| e.to_str());
                for &(ch_idx, suffix) in &secondary_channels {
                    let target_stem = format!("{stem_str}{suffix}");
                    if let Some(cands) = dir_stem_to_paths.get(&(parent.to_path_buf(), target_stem))
                    {
                        let chosen = primary_ext
                            .and_then(|ext| {
                                cands.iter().find(|p| {
                                    p.extension()
                                        .and_then(|e| e.to_str())
                                        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
                                })
                            })
                            .or_else(|| cands.first())
                            .cloned();
                        channel_paths[ch_idx] = chosen;
                    }
                }
            }

            let page_group_label = match source.page_group_mode {
                PageGroupMode::None => None,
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
            let page_group = page_group_label.as_deref().map(stable_page_group_id);

            by_key.insert(
                key.clone(),
                DiscoveredSprite {
                    key,
                    primary_path: path.clone(),
                    channel_paths,
                    page_group,
                    page_group_label,
                    discovery_fingerprint: Some(disc_fp),
                },
            );
        }
    }

    if by_key.is_empty() {
        return Err(PipelineError::NoInputsFound);
    }

    Ok(by_key.into_values().collect())
}

/// Decodes all discovered sprites in parallel into `Arc<PixelBuffer>` channels and computes
/// deterministic BLAKE3 fingerprints. Validates image dimensions against `max_buffer_bytes`
/// BEFORE decoding full pixels and handles extension-based formats like TGA cleanly.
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

    let decoded_results: Vec<Result<DecodedSprite>> = discovered
        .par_iter()
        .map(|item| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(PipelineError::Cancelled);
            }

            let mut sprite_hasher = blake3::Hasher::new();
            sprite_hasher.update(b"tex-packer-sprite-v2\0");
            sprite_hasher.update(item.key.as_bytes());
            sprite_hasher.update(&[0u8]);

            let mut buffers: Vec<Option<Arc<PixelBuffer>>> =
                Vec::with_capacity(channel_specs.len());
            let mut source_paths: Vec<PathBuf> = Vec::with_capacity(channel_specs.len());
            let mut primary_size: Option<Extent> = None;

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
                        sprite_hasher.update(&[0u8]);
                        buffers.push(None);
                    }
                    Some(path) => {
                        source_paths.push(path.clone());
                        let raw_bytes = std::fs::read(path).map_err(|source| PipelineError::Io {
                            path: path.clone(),
                            source,
                        })?;
                        sprite_hasher.update(&[1u8, spec.format as u8]);
                        sprite_hasher.update(blake3::hash(&raw_bytes).as_bytes());

                        let dyn_img = decode_image_with_limits(
                            &raw_bytes,
                            path,
                            spec.format,
                            max_buffer_bytes,
                        )?;

                        let buf = convert_dynamic_image(
                            dyn_img,
                            spec.format,
                            spec.semantic.color_space(),
                            max_buffer_bytes,
                        )?;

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

            Ok(DecodedSprite {
                key: item.key.clone(),
                primary_path: item.primary_path.clone(),
                source_paths,
                content_hash: *sprite_hasher.finalize().as_bytes(),
                channels: buffers,
                page_group: item.page_group,
                page_group_label: item.page_group_label.clone(),
            })
        })
        .collect();

    let mut sprites = Vec::with_capacity(decoded_results.len());
    for res in decoded_results {
        sprites.push(res?);
    }

    let mut set_hasher = blake3::Hasher::new();
    set_hasher.update(b"tex-packer-asset-set-v2\0");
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
        input_fingerprint: *set_hasher.finalize().as_bytes(),
        discovery_fingerprint: shared_disc_fp,
    })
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

fn convert_dynamic_image(
    img: image::DynamicImage,
    format: PixelFormat,
    color_space: ColorSpace,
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

pub(crate) fn resolve_path(base_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

/// Produces a normalized, canonicalized path comparison key (handling Windows case-insensitivity,
/// verbatim `\\?\` prefixes, and nonexistent leaf paths by canonicalizing their nearest existing ancestor).
pub(crate) fn normalize_path_key(path: &Path) -> String {
    let resolved = canonicalize_best_effort(path);
    let mut s = resolved.to_string_lossy().replace('\\', "/");
    if let Some(stripped) = s.strip_prefix("//?/") {
        s = stripped.to_string();
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    #[cfg(windows)]
    {
        s.make_ascii_lowercase();
    }
    s
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        } else {
            break;
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => break,
        }
    }
    let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in tail.into_iter().rev() {
        base.push(part);
    }
    base
}

fn normalize_rel_path(root: &Path, path: &Path) -> String {
    let rel = if root.is_file() {
        path.file_name().map(Path::new).unwrap_or(path)
    } else {
        path.strip_prefix(root).unwrap_or(path)
    };
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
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
