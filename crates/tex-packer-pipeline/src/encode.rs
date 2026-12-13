use std::io::Cursor;

use image::ImageEncoder;
use tex_packer_core::{ColorSpace, PixelBuffer, PixelFormat, RenderedPage};

use crate::error::{PipelineError, Result};
use crate::manifest::{PngCompression, TextureFormat};

/// Encoded texture payload ready to be written to disk or cached.
#[derive(Debug, Clone)]
pub struct EncodedTexture {
    pub bytes: Vec<u8>,
}

/// Encodes a single `PixelBuffer` into PNG bytes using the configured compression level.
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
    }

    Ok(out)
}

/// Encodes a single `PixelBuffer` into lossless WebP bytes.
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
    }

    Ok(out.into_inner())
}

/// Encodes a complete [`RenderedPage`] (base + full per-sprite mip chain) into a spec-compliant
/// KTX2 v2.0 container (uncompressed VkFormat + KHR Basic Data Format Descriptor).
pub fn encode_ktx2(page: &RenderedPage, premultiplied_alpha: bool) -> Result<Vec<u8>> {
    let Some(base) = page.mips.first() else {
        return Err(PipelineError::Encode {
            format: "ktx2",
            reason: "rendered page contains zero mip levels".into(),
        });
    };

    let fmt = base.format();
    let cs = base.color_space();
    let max_mips = tex_packer_core::SamplingOptions::max_mip_levels_for(base.size()) as usize;
    if page.mips.len() > max_mips {
        return Err(PipelineError::Encode {
            format: "ktx2",
            reason: format!(
                "mip chain length {} exceeds max valid levels ({max_mips}) for {}x{}",
                page.mips.len(),
                base.width(),
                base.height()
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
                    "mip level {lvl} has size {}x{}, expected {exp_w}x{exp_h}",
                    buf.width(),
                    buf.height()
                ),
            });
        }
        if buf.format() != fmt || buf.color_space() != cs {
            return Err(PipelineError::Encode {
                format: "ktx2",
                reason: format!("mip level {lvl} format/color-space mismatch with base level"),
            });
        }
        exp_w = (exp_w / 2).max(1);
        exp_h = (exp_h / 2).max(1);
    }

    let vk_format: u32 = match (fmt, cs) {
        (PixelFormat::R8, ColorSpace::Linear) => 9, // VK_FORMAT_R8_UNORM
        (PixelFormat::R8, ColorSpace::Srgb) => 15,  // VK_FORMAT_R8_SRGB
        (PixelFormat::Rg8, ColorSpace::Linear) => 16, // VK_FORMAT_R8G8_UNORM
        (PixelFormat::Rg8, ColorSpace::Srgb) => 22, // VK_FORMAT_R8G8_SRGB
        (PixelFormat::Rgb8, ColorSpace::Linear) => 23, // VK_FORMAT_R8G8B8_UNORM
        (PixelFormat::Rgb8, ColorSpace::Srgb) => 29, // VK_FORMAT_R8G8B8_SRGB
        (PixelFormat::Rgba8, ColorSpace::Linear) => 37, // VK_FORMAT_R8G8B8A8_UNORM
        (PixelFormat::Rgba8, ColorSpace::Srgb) => 43, // VK_FORMAT_R8G8B8A8_SRGB
        (PixelFormat::Bgra8, ColorSpace::Linear) => 44, // VK_FORMAT_B8G8R8A8_UNORM
        (PixelFormat::Bgra8, ColorSpace::Srgb) => 50, // VK_FORMAT_B8G8R8A8_SRGB
    };

    let bpp = fmt.bytes_per_pixel() as u32;
    let level_count = page.mips.len() as u32;

    // Build KHR Basic Data Format Descriptor (DFD).
    let dfd = build_ktx2_dfd(fmt, cs, premultiplied_alpha);

    // Build Key/Value Data (KVD): KTXwriter entry padded to 4-byte boundary.
    let kvd = build_ktx2_kvd();

    let header_size = 80usize;
    let level_index_size = (level_count as usize) * 24;
    let dfd_offset = header_size + level_index_size;
    let kvd_offset = dfd_offset + dfd.len();
    debug_assert!(dfd_offset.is_multiple_of(4) && kvd_offset.is_multiple_of(4));

    // Per KTX2 spec section 3.11: level alignment is lcm(texelBlockSize, 4).
    let level_align = lcm_usize(bpp as usize, 4);

    // Mip levels are stored from smallest (level_count - 1) to largest (0).
    let mut cursor = kvd_offset + kvd.len();
    let mut level_entries = vec![(0u64, 0u64); page.mips.len()];
    for level_idx in (0..page.mips.len()).rev() {
        cursor = align_up(cursor, level_align);
        let len = page.mips[level_idx].bytes().len() as u64;
        level_entries[level_idx] = (cursor as u64, len);
        cursor += len as usize;
    }

    let mut out = Vec::with_capacity(cursor);

    // 1. KTX2 12-byte identifier.
    out.extend_from_slice(&[
        0xAB, 0x4B, 0x54, 0x58, 0x20, 0x32, 0x30, 0xBB, 0x0D, 0x0A, 0x1A, 0x0A,
    ]);
    // 2. Header fields (LE).
    out.extend_from_slice(&vk_format.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // typeSize = 1 for 8-bit formats
    out.extend_from_slice(&base.width().to_le_bytes());
    out.extend_from_slice(&base.height().to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // pixelDepth = 0 (2D)
    out.extend_from_slice(&0u32.to_le_bytes()); // layerCount = 0 (non-array)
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
        out.extend_from_slice(&len.to_le_bytes()); // uncompressedByteLength == byteLength
    }

    // 4. DFD & KVD.
    out.extend_from_slice(&dfd);
    out.extend_from_slice(&kvd);

    // 5. Mip level payloads (smallest to largest).
    for level_idx in (0..page.mips.len()).rev() {
        let (target_offset, _) = level_entries[level_idx];
        while out.len() < target_offset as usize {
            out.push(0);
        }
        out.extend_from_slice(page.mips[level_idx].bytes());
    }

    Ok(out)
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
    match format {
        TextureFormat::Ktx2 => {
            let bytes = encode_ktx2(page, premultiplied_alpha)?;
            Ok(vec![(String::new(), EncodedTexture { bytes })])
        }
        TextureFormat::Png => {
            let mut out = Vec::with_capacity(page.mips.len());
            for (mip_idx, buf) in page.mips.iter().enumerate() {
                let bytes = encode_png(buf, png_compression)?;
                let suffix = if mip_idx == 0 {
                    String::new()
                } else {
                    format!("_mip{mip_idx}")
                };
                out.push((suffix, EncodedTexture { bytes }));
            }
            Ok(out)
        }
        TextureFormat::Webp => {
            let mut out = Vec::with_capacity(page.mips.len());
            for (mip_idx, buf) in page.mips.iter().enumerate() {
                let bytes = encode_webp(buf)?;
                let suffix = if mip_idx == 0 {
                    String::new()
                } else {
                    format!("_mip{mip_idx}")
                };
                out.push((suffix, EncodedTexture { bytes }));
            }
            Ok(out)
        }
    }
}

fn build_ktx2_dfd(fmt: PixelFormat, cs: ColorSpace, premultiplied_alpha: bool) -> Vec<u8> {
    let channel_ids: &[u8] = match fmt {
        PixelFormat::R8 => &[0],
        PixelFormat::Rg8 => &[0, 1],
        PixelFormat::Rgb8 => &[0, 1, 2],
        PixelFormat::Rgba8 => &[0, 1, 2, 15],
        PixelFormat::Bgra8 => &[2, 1, 0, 15],
    };
    let is_srgb = cs == ColorSpace::Srgb;
    let transfer: u8 = if is_srgb { 2 } else { 1 }; // KHR_DF_TRANSFER_SRGB = 2, LINEAR = 1
    let flags: u8 = if premultiplied_alpha && matches!(fmt, PixelFormat::Rgba8 | PixelFormat::Bgra8)
    {
        1 // KHR_DF_FLAG_ALPHA_PREMULTIPLIED
    } else {
        0
    };
    let bpp = fmt.bytes_per_pixel() as u8;

    let block_size: u32 = 24 + 16 * (channel_ids.len() as u32);
    let total_size: u32 = 4 + block_size;

    let mut dfd = Vec::with_capacity(total_size as usize);
    dfd.extend_from_slice(&total_size.to_le_bytes());

    // Descriptor block header (6 u32 words).
    let w0: u32 = 0; // vendorId=0, descriptorType=0 (BASICFORMAT)
    let w1: u32 = 2 | (block_size << 16); // versionNumber=2
    let w2: u32 = 1u32 // KHR_DF_MODEL_RGBSDA
        | (1u32 << 8) // KHR_DF_PRIMARIES_BT709
        | ((transfer as u32) << 16)
        | ((flags as u32) << 24);
    let w3: u32 = 0; // texelBlockDimension = 1x1x1x1 (stored minus 1)
    let w4: u32 = bpp as u32; // bytesPlane0 = bpp
    let w5: u32 = 0;

    for w in [w0, w1, w2, w3, w4, w5] {
        dfd.extend_from_slice(&w.to_le_bytes());
    }

    // Channel sample information (4 u32 words per channel).
    for (idx, &ch_id) in channel_ids.iter().enumerate() {
        let bit_offset = (idx as u32) * 8;
        let bit_len_minus_1 = 7u32;
        // Alpha channel in sRGB formats is always linear (KHR_DF_SAMPLE_DATATYPE_LINEAR = 1 << 4).
        let channel_type = if ch_id == 15 && is_srgb {
            ch_id | 0x10
        } else {
            ch_id
        };
        let s0 = bit_offset | (bit_len_minus_1 << 16) | ((channel_type as u32) << 24);
        let s1 = 0u32; // samplePosition
        let s2 = 0u32; // sampleLower
        let s3 = 255u32; // sampleUpper
        for w in [s0, s1, s2, s3] {
            dfd.extend_from_slice(&w.to_le_bytes());
        }
    }

    dfd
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
