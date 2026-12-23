//! Encode rendered page pixels as PNG, lossless WebP, or KTX2 v2.0.
//!
//! [`encode_rendered_page`] returns one file per mip for PNG and WebP and one
//! file for the whole chain with KTX2. For GPU formats, use
//! [`encode_rendered_page_with_options`] or [`encode_ktx2_array`]. Built-in BC4,
//! BC5, BC6H, and BC7 encoders run in Rust. UASTC and ASTC 4×4 require `toktx`
//! on `PATH` and temporary files, and support only per-page KTX2.
//!
//! The premultiplied-alpha flag describes pixels already rendered in that mode.
//! It does not apply a second multiplication.

use std::io::{Cursor, Read};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use image::ImageEncoder;
use tex_packer_core::{
    ChannelSemantic, ColorSpace, GpuTextureFormat, PixelBuffer, PixelFormat, RenderedPage,
};
use texture_compressor::{
    AlphaPolicy, Bc45Fit, Effort as TcEffort, Format as TcFormat, HdrImageView,
    ImageView as TcView, Settings as TcSettings, encode_hdr, encode_parallel,
};

use crate::error::{PipelineError, Result};
use crate::ktx2_format::{
    KTX2_IDENTIFIER, bc_spec_for, build_bc_dfd, build_uncompressed_dfd, gpu_format_from_ktx2_bytes,
    uncompressed_spec_for,
};
use crate::manifest::{CompressionEffort, GpuCompression, PngCompression, TextureFormat};

/// Encoded texture payload ready to be written to disk or cached.
#[derive(Debug, Clone)]
pub struct EncodedTexture {
    /// Complete file bytes, including the container header.
    pub bytes: Vec<u8>,
    /// GPU format represented by this payload after any conversion or block compression.
    pub gpu_format: GpuTextureFormat,
}

/// Returns the concrete [`GpuTextureFormat`] encoded by [`encode_png`] for `(fmt, cs)`.
#[inline]
pub(crate) const fn gpu_format_for_png(fmt: PixelFormat, cs: ColorSpace) -> GpuTextureFormat {
    match fmt {
        PixelFormat::R8 => GpuTextureFormat::from_uncompressed(PixelFormat::R8, cs),
        PixelFormat::Rg8 | PixelFormat::Rgb8 => {
            GpuTextureFormat::from_uncompressed(PixelFormat::Rgb8, cs)
        }
        PixelFormat::Rgba8 | PixelFormat::Bgra8 => {
            GpuTextureFormat::from_uncompressed(PixelFormat::Rgba8, cs)
        }
        PixelFormat::R16 => GpuTextureFormat::R16Unorm,
        PixelFormat::Rgba16 => GpuTextureFormat::from_uncompressed(PixelFormat::Rgba16, cs),
        PixelFormat::Rgba16F => GpuTextureFormat::Rgba16Unorm,
    }
}

/// Returns the concrete [`GpuTextureFormat`] encoded by [`encode_webp`] for `(fmt, cs)`.
#[inline]
pub(crate) const fn gpu_format_for_webp(fmt: PixelFormat, cs: ColorSpace) -> GpuTextureFormat {
    match fmt {
        PixelFormat::R8 | PixelFormat::Rg8 | PixelFormat::Rgb8 => {
            GpuTextureFormat::from_uncompressed(PixelFormat::Rgb8, cs)
        }
        PixelFormat::Rgba8
        | PixelFormat::Bgra8
        | PixelFormat::R16
        | PixelFormat::Rgba16
        | PixelFormat::Rgba16F => GpuTextureFormat::from_uncompressed(PixelFormat::Rgba8, cs),
    }
}

/// Infers the concrete [`GpuTextureFormat`] of a cached or externally produced encoded blob.
pub(crate) fn infer_encoded_gpu_format(
    container: TextureFormat,
    fmt: PixelFormat,
    cs: ColorSpace,
    bytes: &[u8],
) -> GpuTextureFormat {
    match container {
        TextureFormat::Png => gpu_format_for_png(fmt, cs),
        TextureFormat::Webp => gpu_format_for_webp(fmt, cs),
        TextureFormat::Ktx2 => gpu_format_from_ktx2_bytes(bytes)
            .unwrap_or_else(|| GpuTextureFormat::from_uncompressed(fmt, cs)),
    }
}

/// Encodes a single `PixelBuffer` into PNG bytes using the configured compression level.
///
/// Integer 16-bit inputs retain their precision. Half floats are clamped to
/// `0..=1` and quantized to 16-bit integers. Use KTX2 for HDR values.
pub fn encode_png(buf: &PixelBuffer, compression: PngCompression) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, buf.width(), buf.height());
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(match compression {
        PngCompression::Fast => png::Compression::Fast,
        PngCompression::Default => png::Compression::Balanced,
        PngCompression::Best => png::Compression::High,
    });

    match buf.format() {
        PixelFormat::Rgba8 => {
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().map_err(|e| PipelineError::Encode {
                format: "png",
                reason: e.to_string(),
            })?;
            writer
                .write_image_data(buf.bytes())
                .map_err(|e| PipelineError::Encode {
                    format: "png",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::Rgb8 => {
            encoder.set_color(png::ColorType::Rgb);
            let mut writer = encoder.write_header().map_err(|e| PipelineError::Encode {
                format: "png",
                reason: e.to_string(),
            })?;
            writer
                .write_image_data(buf.bytes())
                .map_err(|e| PipelineError::Encode {
                    format: "png",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::Rg8 => {
            // Promote 2-channel RG8 to 3-channel RGB8 (B=0) for universal PNG GPU loaders.
            encoder.set_color(png::ColorType::Rgb);
            let mut rgb = Vec::with_capacity((buf.width() as usize) * (buf.height() as usize) * 3);
            for px in buf.bytes().as_chunks::<2>().0 {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(0);
            }
            let mut writer = encoder.write_header().map_err(|e| PipelineError::Encode {
                format: "png",
                reason: e.to_string(),
            })?;
            writer
                .write_image_data(&rgb)
                .map_err(|e| PipelineError::Encode {
                    format: "png",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::Bgra8 => {
            encoder.set_color(png::ColorType::Rgba);
            let mut rgba = buf.bytes().to_vec();
            for px in rgba.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
            let mut writer = encoder.write_header().map_err(|e| PipelineError::Encode {
                format: "png",
                reason: e.to_string(),
            })?;
            writer
                .write_image_data(&rgba)
                .map_err(|e| PipelineError::Encode {
                    format: "png",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::R8 => {
            encoder.set_color(png::ColorType::Grayscale);
            let mut writer = encoder.write_header().map_err(|e| PipelineError::Encode {
                format: "png",
                reason: e.to_string(),
            })?;
            writer
                .write_image_data(buf.bytes())
                .map_err(|e| PipelineError::Encode {
                    format: "png",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::R16 => {
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::Sixteen);
            let mut be = Vec::with_capacity(buf.bytes().len());
            for px in buf.bytes().as_chunks::<2>().0 {
                let v = u16::from_le_bytes(*px);
                be.extend_from_slice(&v.to_be_bytes());
            }
            let mut writer = encoder.write_header().map_err(|e| PipelineError::Encode {
                format: "png",
                reason: e.to_string(),
            })?;
            writer
                .write_image_data(&be)
                .map_err(|e| PipelineError::Encode {
                    format: "png",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::Rgba16 => {
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Sixteen);
            let mut be = Vec::with_capacity(buf.bytes().len());
            for px in buf.bytes().as_chunks::<2>().0 {
                let v = u16::from_le_bytes(*px);
                be.extend_from_slice(&v.to_be_bytes());
            }
            let mut writer = encoder.write_header().map_err(|e| PipelineError::Encode {
                format: "png",
                reason: e.to_string(),
            })?;
            writer
                .write_image_data(&be)
                .map_err(|e| PipelineError::Encode {
                    format: "png",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::Rgba16F => {
            // PNG does not store IEEE-754 floats; quantize clamped [0..1] into 16-bit RGBA PNG.
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Sixteen);
            let view = buf.as_view();
            let mut be = Vec::with_capacity(buf.bytes().len());
            for y in 0..buf.height() {
                for x in 0..buf.width() {
                    let f = view.pixel_rgba_f32(x, y);
                    for c in f {
                        let q = (c.clamp(0.0, 1.0) * 65535.0).round() as u16;
                        be.extend_from_slice(&q.to_be_bytes());
                    }
                }
            }
            let mut writer = encoder.write_header().map_err(|e| PipelineError::Encode {
                format: "png",
                reason: e.to_string(),
            })?;
            writer
                .write_image_data(&be)
                .map_err(|e| PipelineError::Encode {
                    format: "png",
                    reason: e.to_string(),
                })?;
        }
    }

    Ok(out)
}

/// Encodes a single `PixelBuffer` into lossless WebP bytes.
///
/// The encoder stores 8-bit samples. Direct calls convert higher precision
/// inputs to RGBA8. Manifest validation rejects those combinations.
pub fn encode_webp(buf: &PixelBuffer) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut out);

    match buf.format() {
        PixelFormat::Rgba8 => encoder
            .write_image(
                buf.bytes(),
                buf.width(),
                buf.height(),
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|e| PipelineError::Encode {
                format: "webp",
                reason: e.to_string(),
            })?,
        PixelFormat::Rgb8 => encoder
            .write_image(
                buf.bytes(),
                buf.width(),
                buf.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| PipelineError::Encode {
                format: "webp",
                reason: e.to_string(),
            })?,
        PixelFormat::Rg8 => {
            let mut rgb = Vec::with_capacity((buf.width() as usize) * (buf.height() as usize) * 3);
            for px in buf.bytes().as_chunks::<2>().0 {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(0);
            }
            encoder
                .write_image(
                    &rgb,
                    buf.width(),
                    buf.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|e| PipelineError::Encode {
                    format: "webp",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::Bgra8 => {
            let mut rgba = buf.bytes().to_vec();
            for px in rgba.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
            encoder
                .write_image(
                    &rgba,
                    buf.width(),
                    buf.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|e| PipelineError::Encode {
                    format: "webp",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::R8 => {
            let mut rgb = Vec::with_capacity((buf.width() as usize) * (buf.height() as usize) * 3);
            for &v in buf.bytes() {
                rgb.push(v);
                rgb.push(v);
                rgb.push(v);
            }
            encoder
                .write_image(
                    &rgb,
                    buf.width(),
                    buf.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|e| PipelineError::Encode {
                    format: "webp",
                    reason: e.to_string(),
                })?;
        }
        PixelFormat::R16 | PixelFormat::Rgba16 | PixelFormat::Rgba16F => {
            let rgba = buf.to_rgba_image();
            encoder
                .write_image(
                    rgba.as_raw(),
                    buf.width(),
                    buf.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|e| PipelineError::Encode {
                    format: "webp",
                    reason: e.to_string(),
                })?;
        }
    }

    Ok(out.into_inner())
}

/// Encodes a complete [`RenderedPage`] (base + full per-sprite mip chain) into a spec-compliant
/// uncompressed KTX2 v2.0 container (VkFormat + KHR Basic Data Format Descriptor).
pub fn encode_ktx2(page: &RenderedPage, premultiplied_alpha: bool) -> Result<Vec<u8>> {
    Ok(encode_ktx2_layers(
        &[page],
        ChannelSemantic::ColorSrgb,
        GpuCompression::None,
        CompressionEffort::Balanced,
        premultiplied_alpha,
        false,
        None,
    )?
    .bytes)
}

/// Encodes a single [`RenderedPage`] into KTX2 v2.0 with optional GPU block compression
/// (`BC4`, `BC5`, `BC6H`, `BC7`, `Auto`, or external `toktx` `UASTC` / `ASTC 4×4`).
///
/// Incompatible channel and codec choices fail. Explicit BC6H also rejects
/// non-opaque alpha or negative/non-finite RGB because `BC6H_UF16` is unsigned RGB only.
/// Automatic compression preserves non-opaque or signed HDR data by keeping the channel uncompressed.
pub fn encode_ktx2_with_compression(
    page: &RenderedPage,
    semantic: ChannelSemantic,
    compression: GpuCompression,
    effort: CompressionEffort,
    premultiplied_alpha: bool,
) -> Result<Vec<u8>> {
    Ok(encode_ktx2_layers(
        &[page],
        semantic,
        compression,
        effort,
        premultiplied_alpha,
        false,
        None,
    )?
    .bytes)
}

/// Packs one or more uniformly sized [`RenderedPage`] layers (one channel across all atlas pages)
/// into a single KTX2 v2.0 `Texture2DArray` (`layerCount = pages.len()`), supporting both
/// uncompressed formats (`R8`..`Rgba16F`) and GPU block compression (`BC4`/`BC5`/`BC6H`/`BC7`).
///
/// Returns an encoding error for empty input, incompatible formats or color
/// spaces, inconsistent mip counts or dimensions, and external codecs.
pub fn encode_ktx2_array(
    pages: &[&RenderedPage],
    semantic: ChannelSemantic,
    compression: GpuCompression,
    effort: CompressionEffort,
    premultiplied_alpha: bool,
) -> Result<Vec<u8>> {
    Ok(encode_ktx2_layers(
        pages,
        semantic,
        compression,
        effort,
        premultiplied_alpha,
        true,
        None,
    )?
    .bytes)
}

pub(crate) fn encode_ktx2_array_textured(
    pages: &[&RenderedPage],
    semantic: ChannelSemantic,
    compression: GpuCompression,
    effort: CompressionEffort,
    premultiplied_alpha: bool,
    cancel: Option<&AtomicBool>,
) -> Result<EncodedTexture> {
    encode_ktx2_layers(
        pages,
        semantic,
        compression,
        effort,
        premultiplied_alpha,
        true,
        cancel,
    )
}

fn encode_ktx2_layers(
    pages: &[&RenderedPage],
    semantic: ChannelSemantic,
    compression: GpuCompression,
    effort: CompressionEffort,
    premultiplied_alpha: bool,
    as_array: bool,
    cancel: Option<&AtomicBool>,
) -> Result<EncodedTexture> {
    let Some(first_page) = pages.first() else {
        return Err(PipelineError::Encode {
            format: "ktx2",
            reason: "cannot encode KTX2 from zero pages".into(),
        });
    };
    let Some(base) = first_page.mips.first() else {
        return Err(PipelineError::Encode {
            format: "ktx2",
            reason: "rendered page contains zero mip levels".into(),
        });
    };

    let fmt = base.format();
    let cs = base.color_space();
    let mip_count = first_page.mips.len();
    let max_mips = tex_packer_core::SamplingOptions::max_mip_levels_for(base.size()) as usize;
    if mip_count > max_mips {
        return Err(PipelineError::Encode {
            format: "ktx2",
            reason: format!(
                "mip chain length {mip_count} exceeds max valid levels ({max_mips}) for {}x{}",
                base.width(),
                base.height()
            ),
        });
    }

    for (p_idx, page) in pages.iter().enumerate() {
        if page.mips.len() != mip_count {
            return Err(PipelineError::Encode {
                format: "ktx2",
                reason: format!(
                    "array layer {p_idx} has {} mip levels, expected {mip_count}",
                    page.mips.len()
                ),
            });
        }
        let mut exp_w = base.width();
        let mut exp_h = base.height();
        for (lvl, buf) in page.mips.iter().enumerate() {
            if buf.width() != exp_w || buf.height() != exp_h {
                return Err(PipelineError::Encode {
                    format: "ktx2",
                    reason: format!(
                        "layer {p_idx} mip level {lvl} has size {}x{}, expected {exp_w}x{exp_h}",
                        buf.width(),
                        buf.height()
                    ),
                });
            }
            if buf.format() != fmt || buf.color_space() != cs {
                return Err(PipelineError::Encode {
                    format: "ktx2",
                    reason: format!(
                        "layer {p_idx} mip level {lvl} format/color-space mismatch with base level"
                    ),
                });
            }
            exp_w = (exp_w / 2).max(1);
            exp_h = (exp_h / 2).max(1);
        }
    }

    let is_normal = matches!(semantic, ChannelSemantic::TangentNormal { .. });
    // Enforce channel format & semantic compatibility identically to `ProjectManifest::validate`.
    match compression {
        GpuCompression::Bc4 if !matches!(fmt, PixelFormat::R8 | PixelFormat::R16) => {
            return Err(PipelineError::Encode {
                format: "ktx2-bc4",
                reason: format!(
                    "BC4 is single-channel and cannot losslessly compress {:?} (use `auto` or `bc7`)",
                    fmt
                ),
            });
        }
        GpuCompression::Bc5 if fmt != PixelFormat::Rg8 && !is_normal => {
            return Err(PipelineError::Encode {
                format: "ktx2-bc5",
                reason: format!(
                    "BC5 is two-channel and only supports RG8 or TangentNormal channels (got {:?})",
                    fmt
                ),
            });
        }
        GpuCompression::Bc7 | GpuCompression::Uastc | GpuCompression::Astc4x4
            if fmt == PixelFormat::Rgba16F =>
        {
            return Err(PipelineError::Encode {
                format: "ktx2-hdr",
                reason: format!(
                    "{:?} is LDR and would clamp Rgba16F HDR energy (use `auto`, `bc6h`, or `none`)",
                    compression
                ),
            });
        }
        GpuCompression::Bc6h if is_normal => {
            return Err(PipelineError::Encode {
                format: "ktx2-bc6h",
                reason: "BC6H cannot compress TangentNormal channels; use `auto` or `bc5`".into(),
            });
        }
        GpuCompression::Bc6h if fmt != PixelFormat::Rgba16F => {
            return Err(PipelineError::Encode {
                format: "ktx2-bc6h",
                reason: format!(
                    "BC6H requires HDR Rgba16F format (got {:?}; use `auto` or `bc7` for LDR)",
                    fmt
                ),
            });
        }
        _ => {}
    }

    // External `toktx` path for UASTC / ASTC 4×4 (builds lossless uncompressed KTX2/PNG first).
    if matches!(compression, GpuCompression::Uastc | GpuCompression::Astc4x4) {
        if as_array {
            return Err(PipelineError::Encode {
                format: "ktx2",
                reason: "external toktx UASTC/ASTC4x4 compression currently supports per-page KTX2; use `compression = \"auto\"` / `bc7`/`bc5`/`bc4`/`bc6h` for KTX2 Texture2DArray".into(),
            });
        }
        let bytes = encode_ktx2_via_toktx(
            first_page,
            semantic,
            compression,
            premultiplied_alpha,
            cancel,
        )?;
        let fallback_gpu = match (compression, cs) {
            (GpuCompression::Uastc, _) => GpuTextureFormat::Uastc,
            (GpuCompression::Astc4x4, ColorSpace::Srgb) => GpuTextureFormat::Astc4x4Srgb,
            _ => GpuTextureFormat::Astc4x4Unorm,
        };
        let gpu_format = gpu_format_from_ktx2_bytes(&bytes).unwrap_or(fallback_gpu);
        return Ok(EncodedTexture { bytes, gpu_format });
    }

    let resolved_bc: Option<TcFormat> = match compression {
        GpuCompression::None => None,
        GpuCompression::Auto => match (semantic, fmt) {
            // Check TangentNormal FIRST so even Rgba16F normal maps select BC5 instead of BC6H!
            (ChannelSemantic::TangentNormal { .. }, _) => Some(TcFormat::Bc5),
            (_, PixelFormat::Rgba16F) => {
                // Unsigned BC6H_UF16 is strictly RGB-only and clamps negative floats to 0.
                // Preserve lossless Rgba16F automatically whenever any mip carries non-opaque
                // alpha OR negative/non-finite RGB values!
                let hdr = inspect_hdr_bc6h_compat(pages);
                if hdr.has_non_opaque_alpha || hdr.has_negative_or_non_finite_rgb {
                    None
                } else {
                    Some(TcFormat::Bc6hUf16)
                }
            }
            (_, PixelFormat::R8 | PixelFormat::R16) => Some(TcFormat::Bc4),
            _ => Some(TcFormat::Bc7),
        },
        GpuCompression::Bc4 => Some(TcFormat::Bc4),
        GpuCompression::Bc5 => Some(TcFormat::Bc5),
        GpuCompression::Bc6h => {
            let hdr = inspect_hdr_bc6h_compat(pages);
            if fmt.has_alpha() && hdr.has_non_opaque_alpha {
                return Err(PipelineError::Encode {
                    format: "ktx2-bc6h",
                    reason: "BC6H is RGB-only and would discard non-opaque alpha values; use `compression = \"auto\"` or `none` to preserve HDR alpha".into(),
                });
            }
            if hdr.has_negative_or_non_finite_rgb {
                return Err(PipelineError::Encode {
                    format: "ktx2-bc6h",
                    reason: "BC6H_UF16 is unsigned and would clip negative or non-finite HDR RGB values; use `compression = \"auto\"` or `none` to preserve signed HDR data".into(),
                });
            }
            Some(TcFormat::Bc6hUf16)
        }
        GpuCompression::Bc7 => Some(TcFormat::Bc7),
        GpuCompression::Uastc | GpuCompression::Astc4x4 => unreachable!(),
    };

    let (vk_format, type_size, block_bytes, gpu_format, dfd): (
        u32,
        u32,
        usize,
        GpuTextureFormat,
        Vec<u8>,
    ) = match resolved_bc {
        None => {
            let spec = uncompressed_spec_for(fmt, cs);
            (
                spec.vk_format,
                spec.type_size,
                spec.block_bytes,
                spec.gpu_format,
                build_uncompressed_dfd(fmt, spec.color_space, premultiplied_alpha),
            )
        }
        Some(bc) => {
            let spec = bc_spec_for(bc, cs);
            (
                spec.vk_format,
                1u32, // KTX2 spec: typeSize = 1 for all _BLOCK formats
                spec.block_bytes,
                spec.gpu_format,
                build_bc_dfd(bc, cs, premultiplied_alpha),
            )
        }
    };

    // Build payload bytes for each mip level (containing all layers 0..pages.len() concatenated).
    let tc_effort = match effort {
        CompressionEffort::Fast => TcEffort::Fast,
        CompressionEffort::Balanced => TcEffort::Balanced,
        CompressionEffort::Quality => TcEffort::Quality,
    };
    let mut level_payloads: Vec<Vec<u8>> = Vec::with_capacity(mip_count);
    for lvl in 0..mip_count {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(PipelineError::Cancelled);
        }
        let mut combined = Vec::new();
        for page in pages {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(PipelineError::Cancelled);
            }
            let buf = &page.mips[lvl];
            match resolved_bc {
                None => combined.extend_from_slice(buf.bytes()),
                Some(bc) => {
                    let blocks =
                        compress_buffer_bcn(buf, bc, tc_effort, semantic, premultiplied_alpha)?;
                    combined.extend_from_slice(&blocks);
                }
            }
        }
        level_payloads.push(combined);
    }

    let level_count = mip_count as u32;
    let layer_count = if as_array { pages.len() as u32 } else { 0u32 };
    let kvd = build_ktx2_kvd();

    let header_size = 80usize;
    let level_index_size = (level_count as usize) * 24;
    let dfd_offset = header_size + level_index_size;
    let kvd_offset = dfd_offset + dfd.len();
    debug_assert!(dfd_offset.is_multiple_of(4) && kvd_offset.is_multiple_of(4));

    // Per KTX2 spec section 3.11: level alignment is lcm(texelBlockSize, 4).
    let level_align = lcm_usize(block_bytes, 4);

    // Mip levels are stored from smallest (level_count - 1) to largest (0).
    let mut cursor = kvd_offset + kvd.len();
    let mut level_entries = vec![(0u64, 0u64); mip_count];
    for level_idx in (0..mip_count).rev() {
        cursor = align_up(cursor, level_align);
        let len = level_payloads[level_idx].len() as u64;
        level_entries[level_idx] = (cursor as u64, len);
        cursor += len as usize;
    }

    let mut out = Vec::with_capacity(cursor);

    // 1. KTX2 12-byte identifier.
    out.extend_from_slice(&KTX2_IDENTIFIER);
    // 2. Header fields (LE).
    out.extend_from_slice(&vk_format.to_le_bytes());
    out.extend_from_slice(&type_size.to_le_bytes());
    out.extend_from_slice(&base.width().to_le_bytes());
    out.extend_from_slice(&base.height().to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // pixelDepth = 0 (2D / 2DArray)
    out.extend_from_slice(&layer_count.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // faceCount = 1
    out.extend_from_slice(&level_count.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // supercompressionScheme = None
    // Index offsets.
    out.extend_from_slice(&(dfd_offset as u32).to_le_bytes());
    out.extend_from_slice(&(dfd.len() as u32).to_le_bytes());
    out.extend_from_slice(&(kvd_offset as u32).to_le_bytes());
    out.extend_from_slice(&(kvd.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes()); // sgdByteOffset
    out.extend_from_slice(&0u64.to_le_bytes()); // sgdByteLength

    debug_assert_eq!(out.len(), header_size);

    // 3. Level Index (ordered 0..level_count).
    for &(offset, len) in &level_entries {
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }

    // 4. DFD & KVD.
    out.extend_from_slice(&dfd);
    out.extend_from_slice(&kvd);

    // 5. Mip level payloads (smallest to largest).
    for level_idx in (0..mip_count).rev() {
        let (target_offset, _) = level_entries[level_idx];
        while out.len() < target_offset as usize {
            out.push(0);
        }
        out.extend_from_slice(&level_payloads[level_idx]);
    }

    Ok(EncodedTexture {
        bytes: out,
        gpu_format,
    })
}

fn compress_buffer_bcn(
    buf: &PixelBuffer,
    bc: TcFormat,
    effort: TcEffort,
    semantic: ChannelSemantic,
    premultiplied_alpha: bool,
) -> Result<Vec<u8>> {
    let w = buf.width();
    let h = buf.height();
    let map_err = |e: texture_compressor::Error| PipelineError::Encode {
        format: "ktx2-bcn",
        reason: e.to_string(),
    };

    match bc {
        TcFormat::Bc6hUf16 => {
            let settings = TcSettings::new(TcFormat::Bc6hUf16, effort);
            let mut f16_samples: Vec<u16> = Vec::with_capacity((w as usize) * (h as usize) * 4);
            if buf.format() == PixelFormat::Rgba16F {
                for ch in buf.bytes().as_chunks::<2>().0 {
                    f16_samples.push(u16::from_le_bytes(*ch));
                }
            } else {
                let view = buf.as_view();
                for y in 0..h {
                    for x in 0..w {
                        let f = view.pixel_rgba_f32(x, y);
                        for c in f {
                            f16_samples.push(tex_packer_core::f32_to_f16(c.max(0.0)));
                        }
                    }
                }
            }
            let hdr_view =
                HdrImageView::rgba_f16(&f16_samples, w, h, w as usize * 4).map_err(map_err)?;
            encode_hdr(hdr_view, &settings).map_err(map_err)
        }
        TcFormat::Bc4 => {
            let settings = TcSettings::new(TcFormat::Bc4, effort);
            let owned_r8: Vec<u8>;
            let view = if buf.format() == PixelFormat::R8 {
                TcView::r8(buf.bytes(), w, h, w as usize).map_err(map_err)?
            } else {
                let pv = buf.as_view();
                owned_r8 = (0..h)
                    .flat_map(|y| (0..w).map(move |x| pv.pixel_rgba(x, y)[0]))
                    .collect();
                TcView::r8(&owned_r8, w, h, w as usize).map_err(map_err)?
            };
            encode_parallel(view, &settings).map_err(map_err)
        }
        TcFormat::Bc5 => {
            let fit = if matches!(semantic, ChannelSemantic::TangentNormal { .. }) {
                Bc45Fit::PeakBounded
            } else {
                Bc45Fit::SquaredError
            };
            let settings = TcSettings::new(TcFormat::Bc5, effort).with_bc45_fit(fit);
            let owned_rg8: Vec<u8>;
            let view = if buf.format() == PixelFormat::Rg8 {
                TcView::rg8(buf.bytes(), w, h, w as usize * 2).map_err(map_err)?
            } else if buf.format() == PixelFormat::Rgba8 {
                TcView::rgba8(buf.bytes(), w, h, w as usize * 4).map_err(map_err)?
            } else {
                let pv = buf.as_view();
                let mut tmp = Vec::with_capacity((w as usize) * (h as usize) * 2);
                for y in 0..h {
                    for x in 0..w {
                        let px = pv.pixel_rgba(x, y);
                        tmp.push(px[0]);
                        tmp.push(px[1]);
                    }
                }
                owned_rg8 = tmp;
                TcView::rg8(&owned_rg8, w, h, w as usize * 2).map_err(map_err)?
            };
            encode_parallel(view, &settings).map_err(map_err)
        }
        _ => {
            // BC7: keep straight-alpha bleed colors intact (`AlphaPolicy::Opaque`), or optimize
            // visible texels when premultiplied (`AlphaPolicy::IgnoreTransparentColour`).
            let alpha_policy = if premultiplied_alpha {
                AlphaPolicy::IgnoreTransparentColour
            } else {
                AlphaPolicy::Opaque
            };
            let settings = TcSettings::new(TcFormat::Bc7, effort).with_alpha(alpha_policy);
            let owned_rgba: Vec<u8>;
            let view = if buf.format() == PixelFormat::Rgba8 {
                TcView::rgba8(buf.bytes(), w, h, w as usize * 4).map_err(map_err)?
            } else {
                owned_rgba = buf.to_rgba_image().into_raw();
                TcView::rgba8(&owned_rgba, w, h, w as usize * 4).map_err(map_err)?
            };
            encode_parallel(view, &settings).map_err(map_err)
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct HdrBc6hCompat {
    has_non_opaque_alpha: bool,
    has_negative_or_non_finite_rgb: bool,
}

/// Inspects ALL mip levels in `pages` for unsigned `BC6H_UF16` compatibility:
/// checks both non-opaque alpha (`a != 1.0`) and negative/non-finite RGB values.
fn inspect_hdr_bc6h_compat(pages: &[&RenderedPage]) -> HdrBc6hCompat {
    let mut out = HdrBc6hCompat::default();
    for rp in pages {
        for mip in &rp.mips {
            let view = mip.as_view();
            let has_alpha = mip.format().has_alpha();
            for y in 0..mip.height() {
                for x in 0..mip.width() {
                    let px = view.pixel_rgba_f32(x, y);
                    if has_alpha && (!px[3].is_finite() || px[3] != 1.0) {
                        out.has_non_opaque_alpha = true;
                    }
                    if !px[0].is_finite()
                        || !px[1].is_finite()
                        || !px[2].is_finite()
                        || px[0] < 0.0
                        || px[1] < 0.0
                        || px[2] < 0.0
                    {
                        out.has_negative_or_non_finite_rgb = true;
                    }
                    if out.has_non_opaque_alpha && out.has_negative_or_non_finite_rgb {
                        return out;
                    }
                }
            }
        }
    }
    out
}

const MAX_CONCURRENT_EXTERNAL_ENCODERS: usize = 2;
const EXTERNAL_ENCODER_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_SUBPROCESS_STDERR_BYTES: usize = 256 * 1024;

static EXTERNAL_ENCODER_SEM: LazyLock<(Mutex<usize>, Condvar)> =
    LazyLock::new(|| (Mutex::new(0), Condvar::new()));

struct ExternalEncoderPermit;

impl ExternalEncoderPermit {
    fn acquire(cancel: Option<&AtomicBool>) -> Result<Self> {
        let (lock, cv) = &*EXTERNAL_ENCODER_SEM;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= MAX_CONCURRENT_EXTERNAL_ENCODERS {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(PipelineError::Cancelled);
            }
            let (guard, _) = cv
                .wait_timeout(active, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            active = guard;
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(PipelineError::Cancelled);
        }
        *active += 1;
        Ok(Self)
    }
}

impl Drop for ExternalEncoderPermit {
    fn drop(&mut self) {
        let (lock, cv) = &*EXTERNAL_ENCODER_SEM;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        cv.notify_one();
    }
}

fn drain_pipe_bounded<R: Read + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut captured = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if captured.len() < max_bytes {
                let take = (max_bytes - captured.len()).min(n);
                captured.extend_from_slice(&chunk[..take]);
            }
        }
        captured
    })
}

/// Runs an external encoder subprocess with bounded concurrency, monotonic timeout,
/// cooperative `cancel` polling, bounded pipe capture, and guaranteed kill+reap.
pub(crate) fn run_external_subprocess(
    mut cmd: Command,
    tool_name: &'static str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    let _permit = ExternalEncoderPermit::acquire(cancel)?;
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(PipelineError::Cancelled);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| PipelineError::Encode {
        format: tool_name,
        reason: format!(
            "failed to launch external `{tool_name}` (install Khronos KTX-Software or use built-in pure-Rust `compression = \"auto\"`/`bc7`/`bc5`/`bc4`/`bc6h`): {e}"
        ),
    })?;

    let stdout_drain = child
        .stdout
        .take()
        .map(|s| drain_pipe_bounded(s, MAX_SUBPROCESS_STDERR_BYTES));
    let stderr_drain = child
        .stderr
        .take()
        .map(|s| drain_pipe_bounded(s, MAX_SUBPROCESS_STDERR_BYTES));

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stdout_drain {
                let _ = h.join();
            }
            if let Some(h) = stderr_drain {
                let _ = h.join();
            }
            return Err(PipelineError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_drain {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_drain {
                        let _ = h.join();
                    }
                    return Err(PipelineError::Encode {
                        format: tool_name,
                        reason: format!(
                            "external `{tool_name}` timed out after {}s and was terminated",
                            timeout.as_secs()
                        ),
                    });
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdout_drain {
                    let _ = h.join();
                }
                if let Some(h) = stderr_drain {
                    let _ = h.join();
                }
                return Err(PipelineError::Encode {
                    format: tool_name,
                    reason: format!("failed waiting on external `{tool_name}`: {e}"),
                });
            }
        }
    };

    if let Some(h) = stdout_drain {
        let _ = h.join();
    }
    let stderr_bytes = stderr_drain.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok((status, stderr_bytes))
}

/// RAII temp directory guard ensuring guaranteed cleanup on early error or panic.
struct TempDirGuard(std::path::PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Optional external `toktx` bridge for Basis Universal UASTC + Zstd or ASTC 4×4 KTX2 output.
fn encode_ktx2_via_toktx(
    page: &RenderedPage,
    semantic: ChannelSemantic,
    compression: GpuCompression,
    premultiplied_alpha: bool,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let base_tmp = std::env::temp_dir();
    let mut tmp_dir = None;
    for _ in 0..32 {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let cand = base_tmp.join(format!("tex-packer-toktx-{}-{ts}-{n}", std::process::id()));
        match std::fs::create_dir(&cand) {
            Ok(()) => {
                tmp_dir = Some(TempDirGuard(cand));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(PipelineError::Io { path: cand, source });
            }
        }
    }
    let tmp_guard = tmp_dir.ok_or_else(|| PipelineError::Encode {
        format: "ktx2-toktx",
        reason: "failed to allocate exclusive temporary directory for toktx".into(),
    })?;
    let tmp_dir = tmp_guard.0.as_path();

    let mut mip_paths = Vec::with_capacity(page.mips.len());
    for (idx, buf) in page.mips.iter().enumerate() {
        let p = tmp_dir.join(format!("mip_{idx}.png"));
        let png_bytes = encode_png(buf, PngCompression::Fast)?;
        std::fs::write(&p, png_bytes).map_err(|source| PipelineError::Io {
            path: p.clone(),
            source,
        })?;
        mip_paths.push(p);
    }
    let out_path = tmp_dir.join("out.ktx2");
    let mut cmd = Command::new("toktx");
    cmd.arg("--t2");
    match compression {
        GpuCompression::Uastc => {
            cmd.args(["--encode", "uastc", "--zcmp", "5"]);
        }
        GpuCompression::Astc4x4 => {
            cmd.args(["--encode", "astc", "--astc_blk_d", "4x4"]);
        }
        _ => {}
    }
    let is_srgb = page.base().color_space() == ColorSpace::Srgb;
    cmd.args(["--assign_oetf", if is_srgb { "srgb" } else { "linear" }]);
    if matches!(semantic, ChannelSemantic::TangentNormal { .. }) {
        cmd.arg("--normal_mode");
    }
    // Note: pixels in `RenderedPage` are already premultiplied when `premultiplied_alpha == true`;
    // NEVER pass `--premultiply` to `toktx` (which would double-darken RGB)! Instead we mark
    // `KHR_DF_FLAG_ALPHA_PREMULTIPLIED` directly in the KTX2 DFD header below.
    if mip_paths.len() > 1 {
        cmd.arg("--mipmap");
        cmd.args(["--levels", &mip_paths.len().to_string()]);
    }
    cmd.arg(&out_path);
    for p in &mip_paths {
        cmd.arg(p);
    }

    let (status, stderr_bytes) =
        run_external_subprocess(cmd, "ktx2-toktx", EXTERNAL_ENCODER_TIMEOUT, cancel)?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(PipelineError::Encode {
            format: "ktx2-toktx",
            reason: format!("toktx exited with {status}: {}", stderr.trim()),
        });
    }
    let mut ktx_bytes = std::fs::read(&out_path).map_err(|source| PipelineError::Io {
        path: out_path,
        source,
    })?;
    if premultiplied_alpha && ktx_bytes.len() >= 80 {
        let dfd_off = u32::from_le_bytes(ktx_bytes[48..52].try_into().unwrap()) as usize;
        let dfd_len = u32::from_le_bytes(ktx_bytes[52..56].try_into().unwrap()) as usize;
        // KTX2 DFD word 2 (`dfd_off + 12..16`) holds `flags` in byte 3 (`dfd_off + 15`).
        if dfd_len >= 16
            && dfd_off
                .checked_add(16)
                .is_some_and(|e| e <= ktx_bytes.len())
        {
            ktx_bytes[dfd_off + 15] |= 1; // KHR_DF_FLAG_ALPHA_PREMULTIPLIED
        }
    }
    Ok(ktx_bytes)
}

/// Encodes a rendered page into one or more `(filename_suffix, EncodedTexture)` artifacts.
///
/// - For `Ktx2`, all mip levels are packed into a single `.ktx2` file (`suffix = ""`).
/// - For `Png` / `Webp`, mip 0 gets `suffix = ""`, and any additional mip `k >= 1` gets
///   `suffix = "_mip{k}"`.
pub fn encode_rendered_page(
    page: &RenderedPage,
    format: TextureFormat,
    png_compression: PngCompression,
    premultiplied_alpha: bool,
) -> Result<Vec<(String, EncodedTexture)>> {
    encode_rendered_page_with_options(
        page,
        ChannelSemantic::ColorSrgb,
        format,
        png_compression,
        GpuCompression::None,
        CompressionEffort::Balanced,
        premultiplied_alpha,
    )
}

/// Full-featured variant of [`encode_rendered_page`] supporting KTX2 GPU block compression.
pub fn encode_rendered_page_with_options(
    page: &RenderedPage,
    semantic: ChannelSemantic,
    format: TextureFormat,
    png_compression: PngCompression,
    compression: GpuCompression,
    effort: CompressionEffort,
    premultiplied_alpha: bool,
) -> Result<Vec<(String, EncodedTexture)>> {
    encode_rendered_page_cancellable(
        page,
        semantic,
        format,
        png_compression,
        compression,
        effort,
        premultiplied_alpha,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_rendered_page_cancellable(
    page: &RenderedPage,
    semantic: ChannelSemantic,
    format: TextureFormat,
    png_compression: PngCompression,
    compression: GpuCompression,
    effort: CompressionEffort,
    premultiplied_alpha: bool,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<(String, EncodedTexture)>> {
    match format {
        TextureFormat::Ktx2 => {
            let tex = encode_ktx2_layers(
                &[page],
                semantic,
                compression,
                effort,
                premultiplied_alpha,
                false,
                cancel,
            )?;
            Ok(vec![(String::new(), tex)])
        }
        TextureFormat::Png => {
            let mut out = Vec::with_capacity(page.mips.len());
            for (mip_idx, buf) in page.mips.iter().enumerate() {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(PipelineError::Cancelled);
                }
                let bytes = encode_png(buf, png_compression)?;
                let gpu_format = gpu_format_for_png(buf.format(), buf.color_space());
                let suffix = if mip_idx == 0 {
                    String::new()
                } else {
                    format!("_mip{mip_idx}")
                };
                out.push((suffix, EncodedTexture { bytes, gpu_format }));
            }
            Ok(out)
        }
        TextureFormat::Webp => {
            let mut out = Vec::with_capacity(page.mips.len());
            for (mip_idx, buf) in page.mips.iter().enumerate() {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(PipelineError::Cancelled);
                }
                let bytes = encode_webp(buf)?;
                let gpu_format = gpu_format_for_webp(buf.format(), buf.color_space());
                let suffix = if mip_idx == 0 {
                    String::new()
                } else {
                    format!("_mip{mip_idx}")
                };
                out.push((suffix, EncodedTexture { bytes, gpu_format }));
            }
            Ok(out)
        }
    }
}

fn build_ktx2_kvd() -> Vec<u8> {
    let payload = format!("KTXwriter\0tex-packer {}\0", env!("CARGO_PKG_VERSION"));
    let payload_bytes = payload.as_bytes();
    let mut kvd = Vec::with_capacity(4 + align_up(payload_bytes.len(), 4));
    kvd.extend_from_slice(&(payload_bytes.len() as u32).to_le_bytes());
    kvd.extend_from_slice(payload_bytes);
    while !kvd.len().is_multiple_of(4) {
        kvd.push(0);
    }
    kvd
}

const fn align_up(val: usize, align: usize) -> usize {
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

const fn gcd_usize(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

const fn lcm_usize(a: usize, b: usize) -> usize {
    (a / gcd_usize(a, b)) * b
}
