//! Build orchestration, output naming, and transactional publishing.
//!
//! [`execute_build`] validates the manifest, obtains decoded inputs, packs the
//! atlas, and checks planned paths and page buffer limits. Use [`BuildRequest::dry_run`]
//! for a write-free preflight or [`execute_build_with_manifest`] to include the
//! project file in the same staged batch as the textures and metadata.
//!
//! Stale-file cleanup and cache persistence follow the output transaction.
//! A cache write error can therefore be returned after the new atlas is live.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rayon::prelude::*;
use tex_packer_core::document::{
    export_texturepacker_array, export_texturepacker_hash, export_texturepacker_hash_page,
};
use tex_packer_core::{
    AnimationClip, AnimationFrame, Atlas, ChannelSpec, ChannelTextureBinding, GpuTextureFormat,
    RenderedPage, TextureContainer,
};

use crate::cache::{
    BuildCache, BuildCacheState, BuildLock, PageHashIndex, bytes_blake3_hex, hex_encode,
    publish_files_transactionally, recover_and_sweep_staging,
};
use crate::codegen::generate_rust_bindings;
use crate::diff::AtlasDiff;
use crate::discover::{
    DecodedAssetSet, DiscoveredAnimation, decode_sprites, discover_sprites, discovery_fingerprint,
};
use crate::encode::{
    EncodedTexture, encode_ktx2_array_textured, encode_rendered_page_cancellable,
    infer_encoded_gpu_format,
};
use crate::error::{PipelineError, Result};
use crate::manifest::{
    BuildMode, ChannelConfig, GpuCompression, MetadataFormat, ProjectManifest, TextureFormat,
};
use crate::paths::{PathKey, normalize_path_key, resolve_path};

/// Execution request for a complete pipeline build or dry-run check.
pub struct BuildRequest<'a> {
    /// Effective project configuration after overrides. Each build validates it before discovery.
    pub manifest: &'a ProjectManifest,
    /// Directory against which relative source, output, and cache paths are resolved.
    pub base_dir: &'a Path,
    /// When `true`, performs full discovery, decoding, layout, overwrite, and memory validation with ZERO disk writes.
    pub dry_run: bool,
    /// Optional cooperative cancellation flag (used by GUI background jobs).
    pub cancel: Option<&'a AtomicBool>,
    /// Reuse these pixels when discovery settings and channel definitions match.
    /// Clear this after source files change, since reuse skips disk discovery.
    pub preloaded_assets: Option<Arc<DecodedAssetSet>>,
    /// When `true`, renders and retains all [`RenderedPage`] pixel buffers in [`BuildReport`].
    pub retain_rendered_pages: bool,
}

/// Summary report produced by [`execute_build`].
#[derive(Debug)]
pub struct BuildReport {
    /// Packed layout and sprite metadata, with texture bindings after encoding.
    pub atlas: Atlas,
    /// Decoded inputs shared with the caller for subsequent repacks.
    pub assets: Arc<DecodedAssetSet>,
    /// Unencoded page and channel buffers, empty unless retention was requested.
    pub rendered_pages: Vec<RenderedPage>,
    /// Texture and metadata directory resolved against the request base.
    pub output_dir: PathBuf,
    /// Destinations checked for this build, including any requested project file but excluding cache files.
    pub planned_files: Vec<PathBuf>,
    /// Published batch paths. Empty for a dry run.
    pub written_files: Vec<PathBuf>,
    /// Obsolete outputs successfully removed after checking ownership and content hashes.
    pub removed_stale_files: Vec<PathBuf>,
    /// True for exact layout reuse. Incremental placement alone counts as a miss.
    pub cache_hit_layout: bool,
    /// Page and channel pairs served from encoded blobs. Each array layer counts separately.
    pub reused_pages: usize,
    /// Page and channel pairs encoded during this build, counting each array layer separately.
    pub reencoded_pages: usize,
    /// Comparison with the previous cached atlas, if available. Dry runs omit texture bindings.
    pub diff_from_previous: Option<AtlasDiff>,
    /// Elapsed wall-clock time for this request in milliseconds.
    pub elapsed_ms: u64,
    /// Whether the request stopped before encoding and publishing.
    pub dry_run: bool,
}

/// Build an atlas or check that its layout and output plan are valid.
///
/// Both modes reject duplicate destinations, non-file targets, and paths that
/// would overwrite inputs, including sidecars and skipped sheets. A dry run
/// checks buffer limits without writing files or invoking encoders like `toktx`.
/// It renders previews only when [`BuildRequest::retain_rendered_pages`] is set.
///
/// A full build stages files before replacement and attempts rollback if a
/// rename fails. Cleanup only removes unprotected stale files whose hashes
/// match the last publish for the same output directory and atlas name.
pub fn execute_build(req: BuildRequest<'_>) -> Result<BuildReport> {
    execute_build_with_manifest(req, None)
}

/// Plans an optional project file relative to the request base. Shares preflight
/// and rollback with atlas outputs. The project file is never stale-cleaned.
pub fn execute_build_with_manifest(
    req: BuildRequest<'_>,
    save_manifest: Option<&Path>,
) -> Result<BuildReport> {
    let started = Instant::now();
    req.manifest.validate()?;
    check_cancelled(req.cancel)?;

    let core_opts = req.manifest.to_core_options()?;
    let output_dir = resolve_path(req.base_dir, &req.manifest.output.dir);
    let output_dir_key = normalize_path_key(&output_dir);

    let cache = req
        .manifest
        .build
        .cache_dir
        .as_ref()
        .map(|d| BuildCache::new(resolve_path(req.base_dir, d)));
    let prev_state = cache
        .as_ref()
        .and_then(|c| c.load_state_scoped(&output_dir_key, &req.manifest.atlas.name));
    let prev_atlas = prev_state
        .as_ref()
        .and_then(|s| Atlas::from_json(&s.atlas_json).ok());

    // 1. Discover & decode (or reuse preloaded Arc asset set when discovery & channel config still match).
    let expected_disc_fp = discovery_fingerprint(req.manifest, req.base_dir);
    let expected_specs: Vec<ChannelSpec> = if req.manifest.channels.is_empty() {
        vec![ChannelSpec::albedo()]
    } else {
        req.manifest
            .channels
            .iter()
            .map(ChannelConfig::to_spec)
            .collect()
    };
    let assets: Arc<DecodedAssetSet> = match req.preloaded_assets {
        Some(pre)
            if pre.discovery_fingerprint == Some(expected_disc_fp)
                && pre.channel_specs == expected_specs =>
        {
            pre
        }
        _ => {
            let discovered = discover_sprites(req.manifest, req.base_dir)?;
            check_cancelled(req.cancel)?;
            let mut decoded = decode_sprites(
                &discovered,
                &req.manifest.channels,
                req.manifest.atlas.max_buffer_bytes,
                req.cancel,
            )?;
            decoded.discovery_fingerprint = Some(expected_disc_fp);
            Arc::new(decoded)
        }
    };
    check_cancelled(req.cancel)?;

    // 2. Prepare zero-copy views & compute layout (with strict mode-aware BLAKE3 cache hit or incremental UV preservation).
    let sprite_inputs = assets.as_sprite_inputs();
    let prepared = Atlas::prepare(&sprite_inputs, &core_opts)?;
    check_cancelled(req.cancel)?;

    let layout_opts_hex = hex_encode(&req.manifest.layout_options_hash());
    let input_fp_hex = hex_encode(&assets.input_fingerprint);

    let mut cache_hit_layout = false;
    let mut atlas = if let (Some(state), Some(prev)) = (&prev_state, &prev_atlas) {
        let can_reuse_exact_layout = state.layout_options_hash == layout_opts_hex
            && state.input_fingerprint == input_fp_hex
            && prev.sprite_infos().len() == prepared.sprite_count()
            && prev.meta().version == env!("CARGO_PKG_VERSION")
            // Reproducible builds MUST NEVER reuse a layout produced by an earlier Incremental build!
            && (req.manifest.build.mode == BuildMode::Incremental
                || state.build_mode == BuildMode::Reproducible);

        if can_reuse_exact_layout {
            cache_hit_layout = true;
            prev.clone()
        } else {
            match req.manifest.build.mode {
                BuildMode::Reproducible => prepared.layout()?,
                BuildMode::Incremental => {
                    let unchanged_keys: HashSet<&str> = assets
                        .sprites
                        .iter()
                        .filter(|s| {
                            state
                                .sprite_hashes
                                .get(&s.key)
                                .is_some_and(|old_h| *old_h == hex_encode(&s.content_hash))
                        })
                        .map(|s| s.key.as_str())
                        .collect();
                    prepared.layout_incremental_with_unchanged(prev, Some(&unchanged_keys))?
                }
            }
        }
    } else {
        prepared.layout()?
    };
    if !cache_hit_layout && !assets.animations.is_empty() {
        let clips = resolve_discovered_animations(&assets.animations, &atlas)?;
        atlas.set_animations(clips)?;
    }
    check_cancelled(req.cancel)?;

    // Clear any texture bindings inherited from a cached layout until actual textures are encoded.
    atlas.clear_textures();

    // 3. Preflight: verify rendered page buffer limits (so `check`/`--dry-run` rejects OOM pages too!).
    validate_rendered_buffer_limits(
        &atlas,
        req.manifest.atlas.max_buffer_bytes,
        req.manifest.output.texture,
        req.manifest.output.texture_array,
        req.manifest.output.compression,
    )?;

    // 4. Plan deterministic output filenames.
    let ext = req.manifest.output.texture.extension();
    let is_array = req.manifest.output.texture_array;
    let mip_suffixes: Vec<String> = match req.manifest.output.texture {
        TextureFormat::Ktx2 => vec![String::new()],
        TextureFormat::Png | TextureFormat::Webp => (0..req.manifest.sampling.mip_levels.max(1))
            .map(|m| {
                if m == 0 {
                    String::new()
                } else {
                    format!("_mip{m}")
                }
            })
            .collect(),
    };
    let extra = if let Some(path) = save_manifest {
        let path = resolve_path(req.base_dir, path);
        let dir = path.parent().unwrap_or(req.base_dir);
        let bytes = req
            .manifest
            .rebase_paths(req.base_dir, dir)
            .to_toml_pretty()?
            .into_bytes();
        Some((path, bytes))
    } else {
        None
    };
    let (mut base_page_files, mut planned_files) = plan_output_files(
        &atlas,
        req.manifest,
        &output_dir,
        is_array,
        ext,
        &mip_suffixes,
        extra.as_ref().map(|(p, _)| p.as_path()),
    );

    // 5. P0 Safety Guard: Refuse if ANY planned output path collides with ANY discovered input image!
    let mut all_targets = planned_files.clone();
    if let Some(c) = &cache {
        all_targets.push(c.state_path_for(&output_dir_key, &req.manifest.atlas.name));
    }
    let _ = check_no_input_overwrite(&all_targets, &assets)?;

    let plan = prepared.bind(&atlas)?;

    // 6. Dry-run fast path: render pages ONLY if GUI explicitly requested preview buffers, ZERO disk writes!
    if req.dry_run {
        let diff_from_previous = prev_atlas.as_ref().map(|prev| {
            let mut prev_no_tex = prev.clone();
            prev_no_tex.clear_textures();
            AtlasDiff::compute(&prev_no_tex, &atlas)
        });
        let rendered_pages = if req.retain_rendered_pages {
            let mut pages_out = Vec::with_capacity(atlas.pages().len() * atlas.channels().len());
            for page in atlas.pages() {
                for ch_idx in 0..atlas.channels().len() {
                    check_cancelled(req.cancel)?;
                    pages_out.push(plan.render_page(page.index, ch_idx)?);
                }
            }
            pages_out
        } else {
            Vec::new()
        };
        return Ok(BuildReport {
            atlas,
            assets,
            rendered_pages,
            output_dir,
            planned_files,
            written_files: Vec::new(),
            removed_stale_files: Vec::new(),
            cache_hit_layout,
            reused_pages: 0,
            reencoded_pages: 0,
            diff_from_previous,
            elapsed_ms: started.elapsed().as_millis() as u64,
            dry_run: true,
        });
    }

    // Acquire cross-process exclusive lock over output_dir (+ cache_dir + manifest parent) BEFORE
    // mutating the filesystem, recovering any crashed staging journal and re-verifying input
    // overwrite safety after directories physically exist on disk!
    let mut lock_dirs: Vec<&Path> = vec![output_dir.as_path()];
    if let Some(ref c) = cache {
        lock_dirs.push(c.dir());
    }
    if let Some((ref mpath, _)) = extra
        && let Some(parent) = mpath.parent()
        && !parent.as_os_str().is_empty()
    {
        lock_dirs.push(parent);
    }
    let _build_lock = BuildLock::acquire(&lock_dirs, None, req.cancel)?;
    recover_and_sweep_staging(&output_dir)?;
    if let Some(ref c) = cache {
        recover_and_sweep_staging(c.dir())?;
        recover_and_sweep_staging(&c.dir().join("blobs"))?;
    }

    // P1-1 fresh cache state under lock: if another concurrent process published while we were
    // decoding, reload `prev_state` and recompute incremental layout cleanly under the lock!
    let mut prev_state = prev_state;
    let mut prev_atlas = prev_atlas;
    let mut plan = plan;
    if let Some(ref c) = cache {
        let fresh_state = c.load_state_scoped(&output_dir_key, &req.manifest.atlas.name);
        let state_changed = match (&prev_state, &fresh_state) {
            (Some(a), Some(b)) => {
                a.input_fingerprint != b.input_fingerprint
                    || a.layout_options_hash != b.layout_options_hash
                    || a.published_files != b.published_files
            }
            (None, Some(_)) | (Some(_), None) => true,
            (None, None) => false,
        };
        if state_changed {
            prev_state = fresh_state;
            prev_atlas = prev_state
                .as_ref()
                .and_then(|s| Atlas::from_json(&s.atlas_json).ok());
            if req.manifest.build.mode == BuildMode::Incremental
                && let (Some(state), Some(prev)) = (&prev_state, &prev_atlas)
            {
                let unchanged_keys: HashSet<&str> = assets
                    .sprites
                    .iter()
                    .filter(|s| {
                        state
                            .sprite_hashes
                            .get(&s.key)
                            .is_some_and(|old_h| *old_h == hex_encode(&s.content_hash))
                    })
                    .map(|s| s.key.as_str())
                    .collect();
                atlas = prepared.layout_incremental_with_unchanged(prev, Some(&unchanged_keys))?;
                if !assets.animations.is_empty() {
                    let clips = resolve_discovered_animations(&assets.animations, &atlas)?;
                    atlas.set_animations(clips)?;
                }
                atlas.clear_textures();
                validate_rendered_buffer_limits(
                    &atlas,
                    req.manifest.atlas.max_buffer_bytes,
                    req.manifest.output.texture,
                    req.manifest.output.texture_array,
                    req.manifest.output.compression,
                )?;
                (base_page_files, planned_files) = plan_output_files(
                    &atlas,
                    req.manifest,
                    &output_dir,
                    is_array,
                    ext,
                    &mip_suffixes,
                    extra.as_ref().map(|(p, _)| p.as_path()),
                );
                plan = prepared.bind(&atlas)?;
            }
        }
    }

    // P0-1 post-mkdir re-check: now that `output_dir` (and manifest parent) physically exist on
    // disk and the final layout is locked in, verify again that no real symlink/alias collides!
    let mut final_targets = planned_files.clone();
    if let Some(c) = &cache {
        final_targets.push(c.state_path_for(&output_dir_key, &req.manifest.atlas.name));
    }
    let protected = check_no_input_overwrite(&final_targets, &assets)?;

    // 7. Render & encode `(page, channel)` tasks (or per-channel KTX2 Texture2DArray) in parallel
    //    with BLAKE3 blob cache reuse.
    let hash_index = cache.as_ref().map(|_| PageHashIndex::new(&atlas, &assets));

    let mut batch_to_publish: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut published_hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut rendered_pages = Vec::new();
    let mut reused_pages = 0usize;
    let mut reencoded_pages = 0usize;
    let mut blobs_to_cache: Vec<(String, String, usize)> = Vec::new();
    let container = match req.manifest.output.texture {
        TextureFormat::Png => TextureContainer::Png,
        TextureFormat::Webp => TextureContainer::Webp,
        TextureFormat::Ktx2 => TextureContainer::Ktx2,
    };
    let mut channel_gpu_formats: Vec<Option<GpuTextureFormat>> = vec![None; atlas.channels().len()];
    let mut channel_files: Vec<Vec<String>> = vec![Vec::new(); atlas.channels().len()];
    // Resolve uniform per-channel compression upfront so multi-page HDR channels never mix
    // BC6H + Rgba16Float across pages AND never silently clip negative/non-finite HDR RGB values!
    let channel_effective_compressions: Vec<GpuCompression> = atlas
        .channels()
        .iter()
        .enumerate()
        .map(|(ch_idx, ch)| {
            if req.manifest.output.texture == TextureFormat::Ktx2
                && req.manifest.output.compression == GpuCompression::Auto
                && ch.format == tex_packer_core::PixelFormat::Rgba16F
                && !matches!(
                    ch.semantic,
                    tex_packer_core::ChannelSemantic::TangentNormal { .. }
                )
            {
                if channel_assets_support_bc6h(&assets, ch_idx, ch.default_fill) {
                    GpuCompression::Bc6h
                } else {
                    GpuCompression::None
                }
            } else {
                req.manifest.output.compression
            }
        })
        .collect();

    if is_array {
        let ch_count = atlas.channels().len();
        struct ArrayArtifact {
            channel_index: usize,
            render_hash: String,
            reused: bool,
            rendered: Vec<RenderedPage>,
            rel: String,
            tex: EncodedTexture,
        }
        let array_results: Vec<Result<ArrayArtifact>> = (0..ch_count)
            .into_par_iter()
            .map(|ch_idx| {
                check_cancelled(req.cancel)?;
                let ch = &atlas.channels()[ch_idx];
                let effective_comp = channel_effective_compressions[ch_idx];
                let rel = array_filename(&req.manifest.atlas.name, ch_idx, &ch.name, ext);
                let render_hash = hash_index
                    .as_ref()
                    .map(|idx| {
                        let mut h = blake3::Hasher::new();
                        h.update(b"tex-packer-ktx2-array-v2\0");
                        for p in atlas.pages() {
                            h.update(
                                idx.compute_with_compression(
                                    req.manifest,
                                    p.index,
                                    ch_idx,
                                    effective_comp,
                                )
                                .as_bytes(),
                            );
                            h.update(&[0u8]);
                        }
                        h.finalize().to_hex().to_string()
                    })
                    .unwrap_or_default();

                if !req.retain_rendered_pages
                    && let Some(c) = &cache
                    && let Some(bytes) = c.load_page_blob(&render_hash, "_array", ext)
                {
                    let gpu_format = infer_encoded_gpu_format(
                        req.manifest.output.texture,
                        ch.format,
                        ch.semantic.color_space(),
                        &bytes,
                    );
                    return Ok(ArrayArtifact {
                        channel_index: ch_idx,
                        render_hash,
                        reused: true,
                        rendered: Vec::new(),
                        rel,
                        tex: EncodedTexture { bytes, gpu_format },
                    });
                }

                let mut ch_pages = Vec::with_capacity(atlas.pages().len());
                for p in atlas.pages() {
                    check_cancelled(req.cancel)?;
                    ch_pages.push(plan.render_page(p.index, ch_idx)?);
                }
                let refs: Vec<&RenderedPage> = ch_pages.iter().collect();
                let premul = ch_pages.first().is_some_and(|rp| rp.premultiplied_alpha);
                let tex = encode_ktx2_array_textured(
                    &refs,
                    ch.semantic,
                    effective_comp,
                    req.manifest.output.compression_effort,
                    premul,
                    req.cancel,
                )?;
                Ok(ArrayArtifact {
                    channel_index: ch_idx,
                    render_hash,
                    reused: false,
                    rendered: if req.retain_rendered_pages {
                        ch_pages
                    } else {
                        Vec::new()
                    },
                    rel,
                    tex,
                })
            })
            .collect();

        let mut arr_arts = Vec::with_capacity(array_results.len());
        for r in array_results {
            arr_arts.push(r?);
        }
        arr_arts.sort_by_key(|a| a.channel_index);
        for art in arr_arts {
            if art.reused {
                reused_pages += atlas.pages().len();
            } else {
                reencoded_pages += atlas.pages().len();
            }
            rendered_pages.extend(art.rendered);
            if cache.is_some() && !art.reused {
                blobs_to_cache.push((art.render_hash, "_array".into(), batch_to_publish.len()));
            }
            channel_gpu_formats[art.channel_index] = Some(art.tex.gpu_format);
            channel_files[art.channel_index].push(art.rel.clone());
            published_hashes.insert(art.rel.clone(), bytes_blake3_hex(&art.tex.bytes));
            batch_to_publish.push((output_dir.join(&art.rel), art.tex.bytes));
        }
        rendered_pages.sort_by_key(|p| (p.page_index, p.channel_index));
    } else {
        let mut tasks = Vec::with_capacity(atlas.pages().len() * atlas.channels().len());
        for page in atlas.pages() {
            for ch_idx in 0..atlas.channels().len() {
                tasks.push((page.index, ch_idx));
            }
        }

        struct PageArtifacts {
            page_index: u32,
            channel_index: usize,
            render_hash: String,
            reused: bool,
            rendered: Option<RenderedPage>,
            files: Vec<(
                String, /* rel_name */
                String, /* suffix */
                EncodedTexture,
            )>,
        }

        let page_results: Vec<Result<PageArtifacts>> = tasks
            .par_iter()
            .map(|&(p_idx, ch_idx)| {
                check_cancelled(req.cancel)?;
                let effective_comp = channel_effective_compressions[ch_idx];
                let render_hash = hash_index
                    .as_ref()
                    .map(|index| {
                        index.compute_with_compression(req.manifest, p_idx, ch_idx, effective_comp)
                    })
                    .unwrap_or_default();
                let ch = &atlas.channels()[ch_idx];
                let ch_name = &ch.name;

                if !req.retain_rendered_pages
                    && let Some(c) = &cache
                {
                    let mut cached_files = Vec::with_capacity(mip_suffixes.len());
                    let mut all_hit = true;
                    for suf in &mip_suffixes {
                        if let Some(bytes) = c.load_page_blob(&render_hash, suf, ext) {
                            let gpu_format = infer_encoded_gpu_format(
                                req.manifest.output.texture,
                                ch.format,
                                ch.semantic.color_space(),
                                &bytes,
                            );
                            let rel = page_filename(
                                &req.manifest.atlas.name,
                                ch_idx,
                                ch_name,
                                p_idx as usize,
                                suf,
                                ext,
                            );
                            cached_files.push((
                                rel,
                                suf.clone(),
                                EncodedTexture { bytes, gpu_format },
                            ));
                        } else {
                            all_hit = false;
                            break;
                        }
                    }
                    if all_hit {
                        return Ok(PageArtifacts {
                            page_index: p_idx,
                            channel_index: ch_idx,
                            render_hash,
                            reused: true,
                            rendered: None,
                            files: cached_files,
                        });
                    }
                }

                let rendered = plan.render_page(p_idx, ch_idx)?;
                check_cancelled(req.cancel)?;
                let encoded = encode_rendered_page_cancellable(
                    &rendered,
                    ch.semantic,
                    req.manifest.output.texture,
                    req.manifest.output.png_compression,
                    effective_comp,
                    req.manifest.output.compression_effort,
                    rendered.premultiplied_alpha,
                    req.cancel,
                )?;

                let files = encoded
                    .into_iter()
                    .map(|(suf, tex)| {
                        let rel = page_filename(
                            &req.manifest.atlas.name,
                            ch_idx,
                            ch_name,
                            p_idx as usize,
                            &suf,
                            ext,
                        );
                        (rel, suf, tex)
                    })
                    .collect();

                Ok(PageArtifacts {
                    page_index: p_idx,
                    channel_index: ch_idx,
                    render_hash,
                    reused: false,
                    rendered: if req.retain_rendered_pages {
                        Some(rendered)
                    } else {
                        None
                    },
                    files,
                })
            })
            .collect();

        let mut artifacts = Vec::with_capacity(page_results.len());
        for res in page_results {
            artifacts.push(res?);
        }
        artifacts.sort_by_key(|a| (a.page_index, a.channel_index));

        for art in artifacts {
            if art.reused {
                reused_pages += 1;
            } else {
                reencoded_pages += 1;
            }
            if let Some(rp) = art.rendered {
                rendered_pages.push(rp);
            }
            for (rel, suf, tex) in art.files {
                if suf.is_empty() {
                    // Record mip-0 base page filename & conservative GPU format per channel.
                    let slot = &mut channel_gpu_formats[art.channel_index];
                    *slot = match *slot {
                        None => Some(tex.gpu_format),
                        Some(prev) if prev == tex.gpu_format => Some(prev),
                        Some(prev) => {
                            if !tex.gpu_format.is_block_compressed() {
                                Some(tex.gpu_format)
                            } else {
                                Some(prev)
                            }
                        }
                    };
                    channel_files[art.channel_index].push(rel.clone());
                }
                if cache.is_some() && !art.reused {
                    blobs_to_cache.push((art.render_hash.clone(), suf, batch_to_publish.len()));
                }
                published_hashes.insert(rel.clone(), bytes_blake3_hex(&tex.bytes));
                batch_to_publish.push((output_dir.join(&rel), tex.bytes));
            }
        }
    }

    // 8. Bind concrete published texture metadata onto `Atlas` before serializing JSON/TPAT/diff.
    let bindings: Vec<ChannelTextureBinding> = atlas
        .channels()
        .iter()
        .enumerate()
        .map(|(ch_idx, ch)| {
            let gpu_format = channel_gpu_formats[ch_idx].unwrap_or_else(|| {
                GpuTextureFormat::from_uncompressed(ch.format, ch.semantic.color_space())
            });
            ChannelTextureBinding {
                channel: ch.name.clone(),
                container,
                gpu_format,
                is_array,
                files: core::mem::take(&mut channel_files[ch_idx]),
            }
        })
        .collect();
    atlas.set_textures(bindings)?;

    let diff_from_previous = prev_atlas
        .as_ref()
        .map(|prev| AtlasDiff::compute(prev, &atlas));

    let atlas_json = atlas.to_json_pretty()?;
    for &meta_fmt in &req.manifest.output.metadata {
        match meta_fmt {
            MetadataFormat::Native => {
                let rel = metadata_filename(&req.manifest.atlas.name, meta_fmt);
                let bytes = atlas_json.as_bytes().to_vec();
                published_hashes.insert(rel.clone(), bytes_blake3_hex(&bytes));
                batch_to_publish.push((output_dir.join(&rel), bytes));
            }
            MetadataFormat::Binary => {
                let rel = metadata_filename(&req.manifest.atlas.name, meta_fmt);
                let bytes = atlas.to_bytes()?;
                published_hashes.insert(rel.clone(), bytes_blake3_hex(&bytes));
                batch_to_publish.push((output_dir.join(&rel), bytes));
            }
            MetadataFormat::Rust => {
                let rel = metadata_filename(&req.manifest.atlas.name, meta_fmt);
                let bytes = generate_rust_bindings(&atlas, &req.manifest.atlas.name).into_bytes();
                published_hashes.insert(rel.clone(), bytes_blake3_hex(&bytes));
                batch_to_publish.push((output_dir.join(&rel), bytes));
            }
            MetadataFormat::TpHash => {
                if atlas.pages().len() > 1 {
                    for page in atlas.pages() {
                        let rel =
                            format!("{}_{}.tp-hash.json", req.manifest.atlas.name, page.index);
                        let content = export_texturepacker_hash_page(
                            &atlas,
                            page.index,
                            &base_page_files[page.index as usize],
                            false,
                        )?;
                        let bytes = content.into_bytes();
                        published_hashes.insert(rel.clone(), bytes_blake3_hex(&bytes));
                        batch_to_publish.push((output_dir.join(&rel), bytes));
                    }
                } else {
                    let rel = metadata_filename(&req.manifest.atlas.name, meta_fmt);
                    let content = export_texturepacker_hash(&atlas, &base_page_files, false)?;
                    let bytes = content.into_bytes();
                    published_hashes.insert(rel.clone(), bytes_blake3_hex(&bytes));
                    batch_to_publish.push((output_dir.join(&rel), bytes));
                }
            }
            MetadataFormat::TpArray => {
                let rel = metadata_filename(&req.manifest.atlas.name, meta_fmt);
                let content = export_texturepacker_array(&atlas, &base_page_files)?;
                let bytes = content.into_bytes();
                published_hashes.insert(rel.clone(), bytes_blake3_hex(&bytes));
                batch_to_publish.push((output_dir.join(&rel), bytes));
            }
        }
    }

    // Final cancellation check right before committing to disk!
    check_cancelled(req.cancel)?;

    // 9. Transactional publish (stages all temps first, backs up replaced files, rolls back on any failure).
    std::fs::create_dir_all(&output_dir).map_err(|source| PipelineError::Io {
        path: output_dir.clone(),
        source,
    })?;
    if let Some((path, bytes)) = extra {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| PipelineError::Io {
                path: parent.into(),
                source,
            })?;
        }
        batch_to_publish.push((path, bytes));
    }
    publish_files_transactionally(&batch_to_publish)?;

    // 10. Clean stale outputs ONLY when previous publish targeted the EXACT SAME canonical output_dir
    //     and atlas_name AND the on-disk file hash still matches what we previously wrote!
    let mut removed_stale_files = Vec::new();
    if req.manifest.output.clean_stale
        && let Some(prev) = &prev_state
        && prev.output_dir_key == output_dir_key
        && prev.atlas_name == req.manifest.atlas.name
    {
        for (old_rel, old_hash) in &prev.published_files {
            if !published_hashes.contains_key(old_rel) {
                let old_path = output_dir.join(old_rel);
                if protected.contains(&PathKey::new(&old_path)) {
                    continue;
                }
                if let Ok(existing_bytes) = std::fs::read(&old_path)
                    && bytes_blake3_hex(&existing_bytes) == *old_hash
                    && std::fs::remove_file(&old_path).is_ok()
                {
                    removed_stale_files.push(old_path);
                }
            }
        }
    }

    // 11. Persist page blobs and updated build cache state AFTER output commit succeeds.
    if let Some(c) = &cache {
        for (render_hash, suf, idx) in blobs_to_cache {
            c.store_page_blob(&render_hash, &suf, ext, &batch_to_publish[idx].1)?;
        }
        let sprite_hashes: BTreeMap<String, String> = assets
            .sprites
            .iter()
            .map(|s| (s.key.clone(), hex_encode(&s.content_hash)))
            .collect();
        c.save_state(&BuildCacheState {
            version: 2,
            build_mode: req.manifest.build.mode,
            layout_options_hash: layout_opts_hex,
            input_fingerprint: input_fp_hex,
            output_dir_key,
            atlas_name: req.manifest.atlas.name.clone(),
            atlas_json,
            sprite_hashes,
            published_files: published_hashes,
        })?;
    }

    let written_files: Vec<PathBuf> = batch_to_publish.into_iter().map(|(p, _)| p).collect();
    Ok(BuildReport {
        atlas,
        assets,
        rendered_pages,
        output_dir,
        planned_files,
        written_files,
        removed_stale_files,
        cache_hit_layout,
        reused_pages,
        reencoded_pages,
        diff_from_previous,
        elapsed_ms: started.elapsed().as_millis() as u64,
        dry_run: false,
    })
}

fn check_no_input_overwrite(
    planned_files: &[PathBuf],
    assets: &DecodedAssetSet,
) -> Result<HashSet<PathKey>> {
    let mut input_map: HashMap<PathKey, &PathBuf> = HashMap::new();
    // Protect EVERY discovered/read input file (including fully-skipped empty grid sheets and sidecars!).
    for p in &assets.input_files {
        input_map.insert(PathKey::new(p), p);
    }
    for sprite in &assets.sprites {
        input_map.insert(PathKey::new(&sprite.primary_path), &sprite.primary_path);
        for p in &sprite.source_paths {
            input_map.insert(PathKey::new(p), p);
        }
    }
    let mut protected = HashSet::new();
    for out_path in planned_files {
        crate::cache::check_target_type(out_path)?;
        let key = PathKey::new(out_path);
        if !protected.insert(key.clone()) {
            return Err(PipelineError::InvalidManifest {
                reason: format!("duplicate output '{}'", out_path.display()),
            });
        }
        if let Some(in_path) = input_map.get(&key) {
            return Err(PipelineError::OutputOverwritesInput {
                output: out_path.clone(),
                input: (*in_path).clone(),
            });
        }
    }
    protected.extend(input_map.into_keys());
    Ok(protected)
}

fn validate_rendered_buffer_limits(
    atlas: &Atlas,
    max_buffer_bytes: usize,
    texture: TextureFormat,
    is_array: bool,
    compression: GpuCompression,
) -> Result<()> {
    let limit = max_buffer_bytes as u128;
    for ch in atlas.channels() {
        let mut array_mip0_bytes: u128 = 0;
        for page in atlas.pages() {
            let bytes = (page.size.width() as u128)
                * (page.size.height() as u128)
                * (ch.format.bytes_per_pixel() as u128);
            if bytes > limit {
                return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
                    requested: bytes,
                    limit: max_buffer_bytes,
                }
                .into());
            }
            array_mip0_bytes = array_mip0_bytes.saturating_add(bytes);
        }
        // Align uncompressed KTX2 Texture2DArray mip-0 total payload with `unpack_atlas` budget
        // so builds never emit a valid uncompressed array exceeding the unpacker's ceiling.
        if is_array
            && texture == TextureFormat::Ktx2
            && compression == GpuCompression::None
            && array_mip0_bytes > limit
        {
            return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
                requested: array_mip0_bytes,
                limit: max_buffer_bytes,
            }
            .into());
        }
    }
    Ok(())
}

/// Deterministic texture filename for `(channel_index, page_index, mip_suffix)`.
///
/// The primary channel omits its name. Pass an empty suffix for the base level
/// and an extension without the leading dot.
///
/// ```
/// use tex_packer_pipeline::page_filename;
///
/// assert_eq!(page_filename("ui", 0, "albedo", 2, "", "png"), "ui_2.png");
/// assert_eq!(page_filename("ui", 1, "mask", 2, "_mip1", "png"), "ui_mask_2_mip1.png");
/// ```
pub fn page_filename(
    atlas_name: &str,
    channel_index: usize,
    channel_name: &str,
    page_index: usize,
    mip_suffix: &str,
    ext: &str,
) -> String {
    if channel_index == 0 {
        format!("{atlas_name}_{page_index}{mip_suffix}.{ext}")
    } else {
        format!("{atlas_name}_{channel_name}_{page_index}{mip_suffix}.{ext}")
    }
}

/// Deterministic single-file `Texture2DArray` filename for `(channel_index, channel_name, ext)`.
pub fn array_filename(
    atlas_name: &str,
    channel_index: usize,
    channel_name: &str,
    ext: &str,
) -> String {
    if channel_index == 0 {
        format!("{atlas_name}.{ext}")
    } else {
        format!("{atlas_name}_{channel_name}.{ext}")
    }
}

/// Deterministic metadata filename for a requested [`MetadataFormat`].
pub fn metadata_filename(atlas_name: &str, fmt: MetadataFormat) -> String {
    match fmt {
        MetadataFormat::Native => format!("{atlas_name}.json"),
        MetadataFormat::Binary => format!("{atlas_name}.atlas.bin"),
        MetadataFormat::Rust => format!("{atlas_name}.rs"),
        MetadataFormat::TpHash => format!("{atlas_name}.tp-hash.json"),
        MetadataFormat::TpArray => format!("{atlas_name}.tp-array.json"),
    }
}

fn resolve_discovered_animations(
    discovered: &[DiscoveredAnimation],
    atlas: &Atlas,
) -> Result<Vec<AnimationClip>> {
    let idx_by_key: HashMap<&str, u32> = atlas
        .sprite_infos()
        .iter()
        .enumerate()
        .map(|(i, s)| (s.key(), i as u32))
        .collect();
    let mut clips = Vec::with_capacity(discovered.len());
    for anim in discovered {
        let mut frames = Vec::with_capacity(anim.frames.len());
        for (fkey, dur) in &anim.frames {
            let Some(&s_idx) = idx_by_key.get(fkey.as_str()) else {
                return Err(PipelineError::InvalidManifest {
                    reason: format!(
                        "animation '{}' references frame sprite '{}' which was omitted from the atlas (e.g. via `empty_sprite = \"skip\"`); set `empty_sprite = \"transparent-pixel\"` to preserve timed blank animation frames",
                        anim.name, fkey
                    ),
                });
            };
            frames.push(AnimationFrame {
                sprite_index: s_idx,
                duration_ms: *dur,
            });
        }
        if !frames.is_empty() {
            clips.push(AnimationClip {
                name: anim.name.clone().into_boxed_str(),
                frames,
                direction: anim.direction,
                repeat: anim.repeat,
            });
        }
    }
    Ok(clips)
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        Err(PipelineError::Cancelled)
    } else {
        Ok(())
    }
}

/// Returns `true` ONLY when every pixel in `assets` for `channel_index` (and `default_fill`)
/// is both fully opaque (`a == 1.0`) AND has non-negative finite RGB values, ensuring unsigned
/// `BC6H_UF16` under `Auto` never drops HDR alpha or clips negative linear data.
fn channel_assets_support_bc6h(
    assets: &DecodedAssetSet,
    channel_index: usize,
    default_fill: [u8; 4],
) -> bool {
    if default_fill[3] < 255 {
        return false;
    }
    for sprite in &assets.sprites {
        if let Some(Some(buf)) = sprite.channels.get(channel_index) {
            let has_alpha = buf.format().has_alpha();
            let view = buf.as_view();
            for y in 0..buf.height() {
                for x in 0..buf.width() {
                    let px = view.pixel_rgba_f32(x, y);
                    if has_alpha && (!px[3].is_finite() || px[3] != 1.0) {
                        return false;
                    }
                    if !px[0].is_finite()
                        || !px[1].is_finite()
                        || !px[2].is_finite()
                        || px[0] < 0.0
                        || px[1] < 0.0
                        || px[2] < 0.0
                    {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn plan_output_files(
    atlas: &Atlas,
    manifest: &ProjectManifest,
    output_dir: &Path,
    is_array: bool,
    ext: &str,
    mip_suffixes: &[String],
    extra_manifest_path: Option<&Path>,
) -> (Vec<String>, Vec<PathBuf>) {
    let base_page_files: Vec<String> = if is_array {
        let arr = array_filename(&manifest.atlas.name, 0, &atlas.channels()[0].name, ext);
        vec![arr; atlas.pages().len()]
    } else {
        (0..atlas.pages().len())
            .map(|p| {
                page_filename(
                    &manifest.atlas.name,
                    0,
                    &atlas.channels()[0].name,
                    p,
                    "",
                    ext,
                )
            })
            .collect()
    };

    let mut planned_rel_files: Vec<String> = Vec::new();
    if is_array {
        for (ch_idx, ch) in atlas.channels().iter().enumerate() {
            planned_rel_files.push(array_filename(&manifest.atlas.name, ch_idx, &ch.name, ext));
        }
    } else {
        for page in atlas.pages() {
            for (ch_idx, ch) in atlas.channels().iter().enumerate() {
                for suf in mip_suffixes {
                    planned_rel_files.push(page_filename(
                        &manifest.atlas.name,
                        ch_idx,
                        &ch.name,
                        page.index as usize,
                        suf,
                        ext,
                    ));
                }
            }
        }
    }
    for &meta_fmt in &manifest.output.metadata {
        if meta_fmt == MetadataFormat::TpHash && atlas.pages().len() > 1 {
            for page in atlas.pages() {
                planned_rel_files.push(format!(
                    "{}_{}.tp-hash.json",
                    manifest.atlas.name, page.index
                ));
            }
        } else {
            planned_rel_files.push(metadata_filename(&manifest.atlas.name, meta_fmt));
        }
    }
    let mut planned_files: Vec<PathBuf> = planned_rel_files
        .iter()
        .map(|rel| output_dir.join(rel))
        .collect();
    if let Some(mpath) = extra_manifest_path {
        planned_files.push(mpath.to_path_buf());
    }
    (base_page_files, planned_files)
}
