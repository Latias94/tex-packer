//! Recover individual sprites from native JSON or `TPAT` binary metadata.
//!
//! [`unpack_atlas`] extracts one channel from PNG, WebP, or uncompressed KTX2
//! pages or array layers. It reverses page rotation and normal swizzles, and
//! restores the original canvas unless [`UnpackOptions::keep_trimmed`] is set.
//! Integer samples are written as PNG, including 16-bit data. Half-float HDR
//! samples are preserved in 32-bit floating-point OpenEXR.
//!
//! Lossless output preserves the extracted samples. It cannot undo earlier
//! quantization, recover discarded margins, or guarantee exact color recovery
//! when reversing premultiplied alpha on the primary sRGB channel.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};

use tex_packer_core::compositing::{
    NormalSwizzleDirection, swizzle_normal_f32, swizzle_normal_u8, swizzle_normal_u16,
};
use tex_packer_core::sampling::{linear_f32_to_srgb, srgb_f32_to_linear};
use tex_packer_core::{
    Atlas, ChannelSemantic, ColorSpace, Extent, GpuTextureFormat, Orientation, PixelBuffer,
    PixelFormat, TextureContainer, f16_to_f32, f32_to_f16,
};

use crate::cache::{check_target_type, publish_files_transactionally};
use crate::encode::encode_png;
use crate::error::{PipelineError, Result};
use crate::ktx2_format::{KTX2_IDENTIFIER, parse_ktx2_dfd_flags, uncompressed_spec_from_vk};
use crate::manifest::{PngCompression, TextureFormat};
use crate::paths::PathKey;
use crate::publish::{array_filename, page_filename};

use tex_packer_core::pixel::DEFAULT_MAX_BUFFER_BYTES as MAX_UNPACK_BUFFER_BYTES;

const MAX_ATLAS_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Options controlling [`unpack_atlas`].
#[derive(Debug, Clone)]
pub struct UnpackOptions {
    /// Directory where unpacked sprites will be written (`.png`, or `.exr` for HDR `Rgba16F`).
    pub output_dir: PathBuf,
    /// Optional explicit directory containing packed page textures (defaults to metadata file's parent).
    pub pages_dir: Option<PathBuf>,
    /// Optional explicit atlas base name (defaults to metadata filename stem).
    pub atlas_name: Option<String>,
    /// Optional explicit texture container format (`png` / `webp` / `ktx2`) to disambiguate mixed outputs.
    pub texture_format: Option<TextureFormat>,
    /// Optional explicit `Texture2DArray` vs per-page mode selector (`Some(true)` forces array `.ktx2`).
    pub texture_array: Option<bool>,
    /// When `true`, writes tight cropped dimensions instead of restoring full `original` canvas size.
    pub keep_trimmed: bool,
    /// Specific channel index to unpack (`0` = primary albedo by default).
    pub channel_index: usize,
}

impl Default for UnpackOptions {
    fn default() -> Self {
        Self {
            output_dir: PathBuf::from("unpacked"),
            pages_dir: None,
            atlas_name: None,
            texture_format: None,
            texture_array: None,
            keep_trimmed: false,
            channel_index: 0,
        }
    }
}

/// Summary report produced by [`unpack_atlas`].
#[derive(Debug, Clone)]
pub struct UnpackReport {
    /// Number of logical sprites exported, including keys that share a packed region.
    pub sprites_written: usize,
    /// Output paths in atlas sprite order for the selected channel.
    pub written_files: Vec<PathBuf>,
}

/// Loads an [`Atlas`] from either Native v4 `.json` or compact binary `TPAT` `.atlas.bin`.
pub fn load_atlas_file(path: &Path) -> Result<Atlas> {
    let meta = std::fs::metadata(path).map_err(|source| PipelineError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.len() > MAX_ATLAS_FILE_BYTES {
        return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
            requested: meta.len() as u128,
            limit: MAX_ATLAS_FILE_BYTES as usize,
        }
        .into());
    }
    let bytes = std::fs::read(path).map_err(|source| PipelineError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if bytes.starts_with(&tex_packer_core::BINARY_MAGIC) {
        return Ok(Atlas::from_bytes(&bytes)?);
    }
    let text = std::str::from_utf8(&bytes).map_err(|e| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: format!("atlas metadata is neither TPAT binary nor valid UTF-8 JSON: {e}"),
    })?;
    Ok(Atlas::from_json(text)?)
}

/// Derives the canonical atlas base name by stripping known metadata suffixes
/// (`.atlas.bin`, `.tp-hash.json`, `.tp-array.json`, `.json`).
///
/// ```
/// use std::path::Path;
/// use tex_packer_pipeline::{infer_atlas_name, metadata_filename, MetadataFormat};
///
/// let file = metadata_filename("icons.dark", MetadataFormat::Binary);
/// assert_eq!(infer_atlas_name(Path::new(&file)), "icons.dark");
/// ```
pub fn infer_atlas_name(path: &Path) -> String {
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("atlas");
    for suffix in [".atlas.bin", ".tp-hash.json", ".tp-array.json", ".json"] {
        if let Some(stem) = fname.strip_suffix(suffix)
            && !stem.is_empty()
        {
            return stem.to_string();
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("atlas")
        .to_string()
}

/// Unpacks every logical sprite from a published atlas metadata file and its texture pages.
///
/// Uses embedded texture bindings when available unless the caller overrides
/// the atlas name, format, or array mode. Ambiguous files, unsupported compressed
/// KTX2 data, inconsistent page geometry, and colliding output paths are errors.
/// The output batch protects the metadata and sibling channel textures.
pub fn unpack_atlas(metadata_path: &Path, opts: &UnpackOptions) -> Result<UnpackReport> {
    let atlas = load_atlas_file(metadata_path)?;
    let ch_spec =
        atlas
            .channels()
            .get(opts.channel_index)
            .ok_or_else(|| PipelineError::InvalidManifest {
                reason: format!(
                    "channel index {} out of range (atlas has {} channels)",
                    opts.channel_index,
                    atlas.channels().len()
                ),
            })?;
    if atlas.pages().is_empty() {
        return Ok(UnpackReport {
            sprites_written: 0,
            written_files: Vec::new(),
        });
    }
    let pages_dir = opts
        .pages_dir
        .clone()
        .or_else(|| metadata_path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let atlas_name = opts
        .atlas_name
        .clone()
        .unwrap_or_else(|| infer_atlas_name(metadata_path));

    let use_embedded_binding =
        opts.texture_format.is_none() && opts.texture_array.is_none() && opts.atlas_name.is_none();
    let (page_buffers, loaded_input_files) = load_channel_pages(
        &atlas,
        &pages_dir,
        &atlas_name,
        opts.channel_index,
        opts.texture_format,
        opts.texture_array,
        use_embedded_binding,
    )?;

    // Validate exact page dimensions & uniform pixel format across all loaded pages BEFORE
    // touching any pixel coordinate or choosing output extensions!
    let mut channel_pixel_format: Option<PixelFormat> = None;
    for page in atlas.pages() {
        let Some(buf) = page_buffers.get(&page.index) else {
            return Err(PipelineError::Decode {
                path: pages_dir.clone(),
                reason: format!("missing decoded texture for page {}", page.index),
            });
        };
        if buf.size() != page.size {
            return Err(PipelineError::Decode {
                path: pages_dir.clone(),
                reason: format!(
                    "page {} texture dimensions {}x{} do not match atlas metadata {}x{}",
                    page.index,
                    buf.width(),
                    buf.height(),
                    page.size.width(),
                    page.size.height()
                ),
            });
        }
        match channel_pixel_format {
            None => channel_pixel_format = Some(buf.format()),
            Some(expected_fmt) if buf.format() != expected_fmt => {
                return Err(PipelineError::Decode {
                    path: pages_dir.clone(),
                    reason: format!(
                        "inconsistent pixel formats across pages for channel '{}' (page {} is {:?}, expected {:?})",
                        ch_spec.name,
                        page.index,
                        buf.format(),
                        expected_fmt
                    ),
                });
            }
            Some(_) => {}
        }
    }

    let normal_rot = ch_spec.semantic.normal_rotation();
    let unpremultiply = opts.channel_index == 0
        && atlas.meta().premultiplied_alpha
        && ch_spec.semantic == ChannelSemantic::ColorSrgb
        && !ch_spec.format.is_float();

    // Protected inputs: metadata file + every loaded file + ALL declared bindings + ALL sibling
    // channel/mip filenames under the effective `atlas_name` (even when `--name` overrides the
    // embedded binding names or when bindings only cover a subset of channels!).
    let mut protected_inputs: HashMap<PathKey, PathBuf> = HashMap::new();
    let mut protect = |p: PathBuf| {
        protected_inputs.insert(PathKey::new(&p), p);
    };
    protect(metadata_path.to_path_buf());
    for p in loaded_input_files {
        protect(p);
    }
    let mip_levels = atlas.meta().mip_levels.max(1);
    let mut bound_channels: HashSet<&str> = HashSet::with_capacity(atlas.textures().len());
    for binding in atlas.textures() {
        bound_channels.insert(binding.channel.as_str());
        for fname in &binding.files {
            protect(pages_dir.join(fname));
            if binding.container != TextureContainer::Ktx2 && mip_levels > 1 {
                let ext = binding.container.as_str();
                if let Some(stem) = fname.strip_suffix(&format!(".{ext}")) {
                    for m in 1..mip_levels {
                        protect(pages_dir.join(format!("{stem}_mip{m}.{ext}")));
                    }
                }
            }
        }
    }
    let protect_default_names_for_all =
        opts.atlas_name.is_some() || opts.texture_format.is_some() || opts.texture_array.is_some();
    for (ch_idx, ch) in atlas.channels().iter().enumerate() {
        if protect_default_names_for_all || !bound_channels.contains(ch.name.as_str()) {
            protect(pages_dir.join(array_filename(&atlas_name, ch_idx, &ch.name, "ktx2")));
            for page in atlas.pages() {
                for ext in ["png", "webp", "ktx2"] {
                    protect(pages_dir.join(page_filename(
                        &atlas_name,
                        ch_idx,
                        &ch.name,
                        page.index as usize,
                        "",
                        ext,
                    )));
                    if ext != "ktx2" && mip_levels > 1 {
                        for m in 1..mip_levels {
                            protect(pages_dir.join(page_filename(
                                &atlas_name,
                                ch_idx,
                                &ch.name,
                                page.index as usize,
                                &format!("_mip{m}"),
                                ext,
                            )));
                        }
                    }
                }
            }
        }
    }

    // Determine output extension deterministically from the validated uniform channel format.
    let is_hdr_out = channel_pixel_format == Some(PixelFormat::Rgba16F);
    let out_ext = if is_hdr_out { "exr" } else { "png" };

    // Pre-compute and validate ALL output paths before writing a single file!
    let mut seen_outputs: HashSet<PathKey> = HashSet::new();
    let mut batch: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(atlas.sprite_infos().len());

    for sv in atlas.sprites() {
        let rel_path = safe_sprite_rel_path(sv.key(), out_ext);
        let out_path = opts.output_dir.join(rel_path);
        check_target_type(&out_path)?;
        let out_key = PathKey::new(&out_path);
        if let Some(in_path) = protected_inputs.get(&out_key) {
            return Err(PipelineError::OutputOverwritesInput {
                output: out_path,
                input: in_path.clone(),
            });
        }
        if !seen_outputs.insert(out_key) {
            return Err(PipelineError::InvalidManifest {
                reason: format!(
                    "unpack output path collision at '{}' (sprite '{}'); distinct sprite keys map to the same filename",
                    out_path.display(),
                    sv.key()
                ),
            });
        }

        let page_buf = &page_buffers[&sv.page_index()];
        let crop = sv.sprite.source.crop;
        let (out_w, out_h, dst_x, dst_y) = if opts.keep_trimmed {
            (crop.w, crop.h, 0u32, 0u32)
        } else {
            (
                sv.sprite.source.original.width(),
                sv.sprite.source.original.height(),
                crop.x,
                crop.y,
            )
        };
        let out_extent = Extent::new(out_w, out_h)?;
        let reg_c = sv.content();
        let src_view = page_buf.as_view();
        let src_fmt = page_buf.format();

        let encoded_bytes = match src_fmt {
            PixelFormat::R16 => {
                let mut out_buf = PixelBuffer::new_zeroed(
                    out_extent,
                    PixelFormat::R16,
                    ColorSpace::Linear,
                    MAX_UNPACK_BUFFER_BYTES,
                )?;
                let b_mut = out_buf.bytes_mut();
                for ly in 0..crop.h {
                    for lx in 0..crop.w {
                        let (px, py) = unrotate_coord(reg_c, lx, ly, crop.h, sv.orientation());
                        let s_off = py as usize * src_view.stride() + px as usize * 2;
                        let d_off =
                            ((dst_y + ly) as usize * out_w as usize + (dst_x + lx) as usize) * 2;
                        b_mut[d_off..d_off + 2]
                            .copy_from_slice(&src_view.bytes()[s_off..s_off + 2]);
                    }
                }
                encode_png(&out_buf, PngCompression::Default)?
            }
            PixelFormat::Rgba16 => {
                let mut out_buf = PixelBuffer::new_zeroed(
                    out_extent,
                    PixelFormat::Rgba16,
                    ch_spec.semantic.color_space(),
                    MAX_UNPACK_BUFFER_BYTES,
                )?;
                let b_mut = out_buf.bytes_mut();
                for ly in 0..crop.h {
                    for lx in 0..crop.w {
                        let (px, py) = unrotate_coord(reg_c, lx, ly, crop.h, sv.orientation());
                        let s_off = py as usize * src_view.stride() + px as usize * 8;
                        let sb = src_view.bytes();
                        let mut rgba16 = [
                            u16::from_le_bytes([sb[s_off], sb[s_off + 1]]),
                            u16::from_le_bytes([sb[s_off + 2], sb[s_off + 3]]),
                            u16::from_le_bytes([sb[s_off + 4], sb[s_off + 5]]),
                            u16::from_le_bytes([sb[s_off + 6], sb[s_off + 7]]),
                        ];
                        if sv.orientation() == Orientation::Rotated90Cw
                            && let Some(mode) = normal_rot
                        {
                            rgba16 = swizzle_normal_u16(
                                rgba16,
                                mode,
                                NormalSwizzleDirection::Inverse90Cw,
                            );
                        }
                        if unpremultiply {
                            rgba16 = unpremultiply_srgb_u16(rgba16);
                        }
                        let d_off =
                            ((dst_y + ly) as usize * out_w as usize + (dst_x + lx) as usize) * 8;
                        for (k, v) in rgba16.into_iter().enumerate() {
                            b_mut[d_off + k * 2..d_off + k * 2 + 2]
                                .copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
                encode_png(&out_buf, PngCompression::Default)?
            }
            PixelFormat::Rgba16F => {
                let req_bytes = (out_w as u128)
                    .saturating_mul(out_h as u128)
                    .saturating_mul(16);
                if req_bytes > MAX_UNPACK_BUFFER_BYTES as u128 {
                    return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
                        requested: req_bytes,
                        limit: MAX_UNPACK_BUFFER_BYTES,
                    }
                    .into());
                }
                let f32_len = (out_w as usize) * (out_h as usize) * 4;
                let mut raw_f32: Vec<f32> = Vec::new();
                raw_f32.try_reserve_exact(f32_len).map_err(|_| {
                    tex_packer_core::TexPackerError::AllocationLimitExceeded {
                        requested: req_bytes,
                        limit: MAX_UNPACK_BUFFER_BYTES,
                    }
                })?;
                raw_f32.resize(f32_len, 0.0);
                let mut exr_img = image::Rgba32FImage::from_raw(out_w, out_h, raw_f32)
                    .expect("validated Rgba32FImage buffer size matches");
                for ly in 0..crop.h {
                    for lx in 0..crop.w {
                        let (px, py) = unrotate_coord(reg_c, lx, ly, crop.h, sv.orientation());
                        let mut rgba = src_view.pixel_rgba_f32(px, py);
                        if sv.orientation() == Orientation::Rotated90Cw
                            && let Some(mode) = normal_rot
                        {
                            rgba =
                                swizzle_normal_f32(rgba, mode, NormalSwizzleDirection::Inverse90Cw);
                        }
                        // Quantize cleanly through f16 round-trip for exact bit fidelity.
                        let q = [
                            f16_to_f32(f32_to_f16(rgba[0])),
                            f16_to_f32(f32_to_f16(rgba[1])),
                            f16_to_f32(f32_to_f16(rgba[2])),
                            f16_to_f32(f32_to_f16(rgba[3])),
                        ];
                        exr_img.put_pixel(dst_x + lx, dst_y + ly, image::Rgba(q));
                    }
                }
                let mut cursor = Cursor::new(Vec::new());
                image::DynamicImage::ImageRgba32F(exr_img)
                    .write_to(&mut cursor, image::ImageFormat::OpenExr)
                    .map_err(|e| PipelineError::Encode {
                        format: "exr",
                        reason: e.to_string(),
                    })?;
                cursor.into_inner()
            }
            _ => {
                let mut out_buf = PixelBuffer::new_zeroed(
                    out_extent,
                    PixelFormat::Rgba8,
                    ch_spec.semantic.color_space(),
                    MAX_UNPACK_BUFFER_BYTES,
                )?;
                for ly in 0..crop.h {
                    for lx in 0..crop.w {
                        let (px, py) = unrotate_coord(reg_c, lx, ly, crop.h, sv.orientation());
                        let mut rgba = src_view.pixel_rgba(px, py);
                        if sv.orientation() == Orientation::Rotated90Cw
                            && let Some(mode) = normal_rot
                        {
                            rgba =
                                swizzle_normal_u8(rgba, mode, NormalSwizzleDirection::Inverse90Cw);
                        }
                        if unpremultiply {
                            rgba = unpremultiply_srgb_u8(rgba);
                        }
                        let doff =
                            ((dst_y + ly) as usize * out_w as usize + (dst_x + lx) as usize) * 4;
                        out_buf.bytes_mut()[doff..doff + 4].copy_from_slice(&rgba);
                    }
                }
                encode_png(&out_buf, PngCompression::Default)?
            }
        };

        batch.push((out_path, encoded_bytes));
    }

    for (out_path, _) in &batch {
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| PipelineError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    publish_files_transactionally(&batch)?;
    let written_files: Vec<PathBuf> = batch.into_iter().map(|(p, _)| p).collect();

    Ok(UnpackReport {
        sprites_written: written_files.len(),
        written_files,
    })
}

#[inline]
fn unrotate_coord(
    reg_c: tex_packer_core::Rect,
    lx: u32,
    ly: u32,
    crop_h: u32,
    orientation: Orientation,
) -> (u32, u32) {
    match orientation {
        Orientation::Upright => (reg_c.x + lx, reg_c.y + ly),
        // Inverse of 90° CW `(lx, ly) -> (crop_h - 1 - ly, lx)`.
        Orientation::Rotated90Cw => (reg_c.x + (crop_h - 1 - ly), reg_c.y + lx),
    }
}

fn unpremultiply_srgb_u8(rgba: [u8; 4]) -> [u8; 4] {
    let a = rgba[3];
    if a == 0 || a == 255 {
        return rgba;
    }
    let af = a as f32 / 255.0;
    let un = |c: u8| -> u8 {
        let lin = (srgb_f32_to_linear(c as f32 / 255.0) / af).clamp(0.0, 1.0);
        (linear_f32_to_srgb(lin) * 255.0).round() as u8
    };
    [un(rgba[0]), un(rgba[1]), un(rgba[2]), a]
}

fn unpremultiply_srgb_u16(rgba: [u16; 4]) -> [u16; 4] {
    let a = rgba[3];
    if a == 0 || a == u16::MAX {
        return rgba;
    }
    let af = a as f32 / 65535.0;
    let un = |c: u16| -> u16 {
        let lin = (srgb_f32_to_linear(c as f32 / 65535.0) / af).clamp(0.0, 1.0);
        (linear_f32_to_srgb(lin) * 65535.0).round() as u16
    };
    [un(rgba[0]), un(rgba[1]), un(rgba[2]), a]
}

enum DetectedSource {
    Ktx2Array(PathBuf),
    PerPage {
        ext: &'static str,
        paths: Vec<(u32, PathBuf)>,
    },
}

fn load_channel_pages(
    atlas: &Atlas,
    pages_dir: &Path,
    atlas_name: &str,
    channel_index: usize,
    explicit_format: Option<TextureFormat>,
    explicit_array: Option<bool>,
    use_embedded_binding: bool,
) -> Result<(HashMap<u32, PixelBuffer>, Vec<PathBuf>)> {
    let ch = &atlas.channels()[channel_index];

    // 0. Prefer exact published `ChannelTextureBinding` embedded in `Atlas` when no explicit
    //    format/array/name override was supplied (zero directory guessing, immune to stale files!).
    let mut expected_binding: Option<(TextureContainer, GpuTextureFormat)> = None;
    let chosen = if use_embedded_binding && let Some(binding) = atlas.texture_binding(&ch.name) {
        expected_binding = Some((binding.container, binding.gpu_format));
        if atlas.pages().is_empty() {
            return Ok((HashMap::new(), Vec::new()));
        }
        if binding.is_array {
            let arr_path = pages_dir.join(&binding.files[0]);
            if !arr_path.is_file() {
                return Err(PipelineError::Decode {
                    path: arr_path,
                    reason: format!(
                        "atlas texture binding for channel '{}' references missing KTX2 array file '{}'",
                        ch.name, binding.files[0]
                    ),
                });
            }
            DetectedSource::Ktx2Array(arr_path)
        } else {
            let ext = match binding.container {
                TextureContainer::Png => "png",
                TextureContainer::Webp => "webp",
                TextureContainer::Ktx2 => "ktx2",
            };
            let mut paths = Vec::with_capacity(binding.files.len());
            for (idx, fname) in binding.files.iter().enumerate() {
                let p = pages_dir.join(fname);
                if !p.is_file() {
                    return Err(PipelineError::Decode {
                        path: p,
                        reason: format!(
                            "atlas texture binding for channel '{}' page {idx} references missing file '{fname}'",
                            ch.name
                        ),
                    });
                }
                paths.push((idx as u32, p));
            }
            DetectedSource::PerPage { ext, paths }
        }
    } else {
        let mut candidates: Vec<(&'static str, DetectedSource)> = Vec::new();

        // 1. Check Texture2DArray candidate if allowed by explicit flags.
        if explicit_array != Some(false)
            && matches!(explicit_format, None | Some(TextureFormat::Ktx2))
        {
            let arr_path =
                pages_dir.join(array_filename(atlas_name, channel_index, &ch.name, "ktx2"));
            if arr_path.is_file() {
                candidates.push(("ktx2-array", DetectedSource::Ktx2Array(arr_path)));
            }
        }

        // 2. Check per-page candidates for allowed extensions.
        if explicit_array != Some(true) {
            let exts: &[&'static str] = match explicit_format {
                Some(TextureFormat::Png) => &["png"],
                Some(TextureFormat::Webp) => &["webp"],
                Some(TextureFormat::Ktx2) => &["ktx2"],
                None => &["png", "webp", "ktx2"],
            };
            for &ext in exts {
                let mut paths = Vec::with_capacity(atlas.pages().len());
                let mut all_present = !atlas.pages().is_empty();
                for page in atlas.pages() {
                    let cand = pages_dir.join(page_filename(
                        atlas_name,
                        channel_index,
                        &ch.name,
                        page.index as usize,
                        "",
                        ext,
                    ));
                    if cand.is_file() {
                        paths.push((page.index, cand));
                    } else {
                        all_present = false;
                        break;
                    }
                }
                if all_present {
                    candidates.push((ext, DetectedSource::PerPage { ext, paths }));
                }
            }
        }

        if candidates.is_empty() {
            return Err(PipelineError::Decode {
                path: pages_dir.to_path_buf(),
                reason: format!(
                    "could not locate page texture(s) for atlas '{atlas_name}' channel '{}' in '{}'",
                    ch.name,
                    pages_dir.display()
                ),
            });
        }
        if candidates.len() > 1 {
            let labels: Vec<&str> = candidates.iter().map(|(l, _)| *l).collect();
            return Err(PipelineError::Decode {
                path: pages_dir.to_path_buf(),
                reason: format!(
                    "multiple conflicting texture formats found for '{atlas_name}' channel '{}': [{}]; pass explicit texture_format / texture_array (`--format` / `--texture-array`) to disambiguate",
                    ch.name,
                    labels.join(", ")
                ),
            });
        }

        candidates.pop().unwrap().1
    };

    let expected_premul =
        (channel_index == 0 && ch.semantic == ChannelSemantic::ColorSrgb && !ch.format.is_float())
            .then_some(atlas.meta().premultiplied_alpha);

    match chosen {
        DetectedSource::Ktx2Array(arr_path) => {
            let bytes = std::fs::read(&arr_path).map_err(|source| PipelineError::Io {
                path: arr_path.clone(),
                source,
            })?;
            let (layers, decoded_gpu) =
                decode_uncompressed_ktx2_mip0(&bytes, &arr_path, true, expected_premul)?;
            if let Some((_, exp_gpu)) = expected_binding
                && decoded_gpu != exp_gpu
            {
                return Err(PipelineError::Decode {
                    path: arr_path,
                    reason: format!(
                        "KTX2 array GPU format {:?} does not match atlas texture binding {:?}",
                        decoded_gpu, exp_gpu
                    ),
                });
            }
            if layers.len() != atlas.pages().len() {
                return Err(PipelineError::Decode {
                    path: arr_path,
                    reason: format!(
                        "KTX2 Texture2DArray has {} layer(s), expected exact match with {} atlas page(s)",
                        layers.len(),
                        atlas.pages().len()
                    ),
                });
            }
            let mut map = HashMap::with_capacity(layers.len());
            for (idx, buf) in layers.into_iter().enumerate() {
                map.insert(idx as u32, buf);
            }
            Ok((map, vec![arr_path]))
        }
        DetectedSource::PerPage { ext, paths } => {
            let mut map = HashMap::with_capacity(paths.len());
            let mut loaded_files = Vec::with_capacity(paths.len());
            for (page_idx, path) in paths {
                let raw = std::fs::read(&path).map_err(|source| PipelineError::Io {
                    path: path.clone(),
                    source,
                })?;
                if let Some((exp_container, _)) = expected_binding {
                    validate_container_magic(&raw, exp_container, &path)?;
                }
                let buf = if ext == "ktx2" {
                    let (mut layers, decoded_gpu) =
                        decode_uncompressed_ktx2_mip0(&raw, &path, false, expected_premul)?;
                    if let Some((_, exp_gpu)) = expected_binding
                        && decoded_gpu != exp_gpu
                    {
                        return Err(PipelineError::Decode {
                            path: path.clone(),
                            reason: format!(
                                "KTX2 page GPU format {:?} does not match atlas texture binding {:?}",
                                decoded_gpu, exp_gpu
                            ),
                        });
                    }
                    layers.swap_remove(0)
                } else {
                    let img = image::load_from_memory(&raw).map_err(|e| PipelineError::Decode {
                        path: path.clone(),
                        reason: e.to_string(),
                    })?;
                    let buf = PixelBuffer::from_dynamic_image(&img, ch.semantic.color_space())?;
                    if let Some((_, exp_gpu)) = expected_binding {
                        validate_raster_format_against_binding(buf.format(), exp_gpu, &path)?;
                    }
                    buf
                };
                map.insert(page_idx, buf);
                loaded_files.push(path);
            }
            Ok((map, loaded_files))
        }
    }
}

fn validate_container_magic(raw: &[u8], expected: TextureContainer, path: &Path) -> Result<()> {
    let ok = match expected {
        TextureContainer::Png => raw.starts_with(b"\x89PNG\r\n\x1a\n"),
        TextureContainer::Webp => {
            raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WEBP"
        }
        TextureContainer::Ktx2 => raw.starts_with(&KTX2_IDENTIFIER),
    };
    if !ok {
        return Err(PipelineError::Decode {
            path: path.to_path_buf(),
            reason: format!(
                "file header does not match expected container {:?}",
                expected
            ),
        });
    }
    Ok(())
}

fn validate_raster_format_against_binding(
    decoded: PixelFormat,
    expected: GpuTextureFormat,
    path: &Path,
) -> Result<()> {
    let ok = match expected {
        GpuTextureFormat::R8Unorm | GpuTextureFormat::R8Srgb => {
            matches!(
                decoded,
                PixelFormat::R8 | PixelFormat::Rgb8 | PixelFormat::Rgba8
            )
        }
        GpuTextureFormat::Rg8Unorm | GpuTextureFormat::Rg8Srgb => {
            matches!(decoded, PixelFormat::Rgb8 | PixelFormat::Rgba8)
        }
        GpuTextureFormat::Rgb8Unorm | GpuTextureFormat::Rgb8Srgb => {
            matches!(decoded, PixelFormat::Rgb8 | PixelFormat::Rgba8)
        }
        GpuTextureFormat::Rgba8Unorm
        | GpuTextureFormat::Rgba8Srgb
        | GpuTextureFormat::Bgra8Unorm
        | GpuTextureFormat::Bgra8Srgb => matches!(decoded, PixelFormat::Rgba8 | PixelFormat::Bgra8),
        GpuTextureFormat::R16Unorm => matches!(decoded, PixelFormat::R16),
        GpuTextureFormat::Rgba16Unorm | GpuTextureFormat::Rgba16Srgb => {
            matches!(decoded, PixelFormat::Rgba16)
        }
        _ => false,
    };
    if !ok {
        return Err(PipelineError::Decode {
            path: path.to_path_buf(),
            reason: format!(
                "decoded raster format {:?} does not match atlas texture binding {:?}",
                decoded, expected
            ),
        });
    }
    Ok(())
}

/// Minimal spec-compliant uncompressed KTX2 v2.0 mip-0 reader (supports both 2D and Texture2DArray).
fn decode_uncompressed_ktx2_mip0(
    raw: &[u8],
    path: &Path,
    expect_array: bool,
    expected_premultiplied: Option<bool>,
) -> Result<(Vec<PixelBuffer>, GpuTextureFormat)> {
    let err = |msg: &str| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: format!("ktx2 unpack: {msg}"),
    };
    if raw.len() < 80 + 24 {
        return Err(err("file shorter than KTX2 header"));
    }
    if raw[..12] != KTX2_IDENTIFIER {
        return Err(err("invalid KTX2 signature"));
    }
    let u32_at = |off: usize| u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
    let u64_at = |off: usize| u64::from_le_bytes(raw[off..off + 8].try_into().unwrap());

    let vk_format = u32_at(12);
    let type_size = u32_at(16);
    let width = u32_at(20);
    let height = u32_at(24);
    let pixel_depth = u32_at(28);
    let raw_layer_count = u32_at(32);
    let face_count = u32_at(36);
    let level_count = u32_at(40);
    let supercomp = u32_at(44);
    let dfd_off = u32_at(48) as usize;
    let dfd_len = u32_at(52) as usize;

    if pixel_depth != 0 {
        return Err(err("3D KTX2 textures (pixelDepth != 0) are not supported"));
    }
    if face_count != 1 {
        return Err(err(
            "cubemap KTX2 textures (faceCount != 1) are not supported",
        ));
    }
    // Per KTX2 spec: levelCount == 0 means 1 stored base level (app-generated mipmaps).
    let stored_levels = level_count.max(1) as usize;
    if 80usize
        .checked_add(stored_levels.saturating_mul(24))
        .is_none_or(|e| e > raw.len())
    {
        return Err(err("KTX2 level index truncated"));
    }
    if expect_array && raw_layer_count == 0 {
        return Err(err("expected KTX2 Texture2DArray (layerCount >= 1)"));
    }
    if !expect_array && raw_layer_count != 0 {
        return Err(err(
            "expected non-array 2D KTX2 page texture (layerCount == 0)",
        ));
    }
    let layer_count = raw_layer_count.max(1) as usize;
    if supercomp != 0 {
        return Err(err(
            "supercompressed KTX2 cannot be unpacked without external transcoder",
        ));
    }
    let dfd_flags = parse_ktx2_dfd_flags(raw, dfd_off, dfd_len);
    if vk_format == 91 && dfd_flags.is_none() {
        return Err(err(
            "KTX2 RGBA16_UNORM texture is missing a valid Data Format Descriptor",
        ));
    }
    if let (Some(exp_pm), Some(flags)) = (expected_premultiplied, dfd_flags)
        && flags.premultiplied_alpha != exp_pm
    {
        return Err(err(
            "KTX2 DFD premultiplied-alpha flag conflicts with atlas metadata",
        ));
    }
    let spec = uncompressed_spec_from_vk(vk_format, dfd_flags).ok_or_else(|| {
        err("block-compressed KTX2 (BCn/ASTC) cannot be unpacked directly; use uncompressed PNG/WebP/KTX2")
    })?;
    if type_size != spec.type_size {
        return Err(err("KTX2 typeSize does not match VkFormat"));
    }
    let (fmt, cs) = (spec.pixel_format, spec.color_space);

    let lvl0_offset = usize::try_from(u64_at(80)).map_err(|_| err("KTX2 mip 0 offset overflow"))?;
    let lvl0_len = usize::try_from(u64_at(88)).map_err(|_| err("KTX2 mip 0 length overflow"))?;
    if lvl0_offset
        .checked_add(lvl0_len)
        .is_none_or(|e| e > raw.len())
    {
        return Err(err("KTX2 mip 0 payload out of bounds"));
    }
    let layer_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(fmt.bytes_per_pixel()))
        .ok_or_else(|| err("KTX2 layer byte length overflow"))?;
    let total_bytes = layer_bytes
        .checked_mul(layer_count)
        .ok_or_else(|| err("KTX2 array total byte overflow"))?;
    if total_bytes > MAX_UNPACK_BUFFER_BYTES {
        return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
            requested: total_bytes as u128,
            limit: MAX_UNPACK_BUFFER_BYTES,
        }
        .into());
    }
    if total_bytes != lvl0_len {
        return Err(err(
            "KTX2 mip 0 payload length does not match exact uncompressed layer dimensions",
        ));
    }

    let extent = Extent::new(width, height)?;
    let mut out = Vec::with_capacity(layer_count);
    for l in 0..layer_count {
        let start = lvl0_offset + l * layer_bytes;
        let slice = raw[start..start + layer_bytes].to_vec();
        out.push(PixelBuffer::from_raw(extent, fmt, cs, slice)?);
    }
    Ok((out, spec.gpu_format))
}

fn safe_sprite_rel_path(key: &str, ext: &str) -> PathBuf {
    let mut parts: Vec<String> = Vec::new();
    for seg in key.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
        }
        let cleaned: String = seg
            .chars()
            .map(|c| {
                if matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        if !cleaned.is_empty() {
            parts.push(cleaned);
        }
    }
    if parts.is_empty() {
        parts.push("sprite".to_string());
    }
    // Append `.png`/`.exr` WITHOUT replacing dots in keys like `hero.idle` / `hero.run`!
    let suffix = format!(".{ext}");
    if let Some(last) = parts.last_mut()
        && !last.to_ascii_lowercase().ends_with(&suffix)
    {
        last.push_str(&suffix);
    }
    let mut rel = PathBuf::new();
    for p in parts {
        rel.push(p);
    }
    rel
}
