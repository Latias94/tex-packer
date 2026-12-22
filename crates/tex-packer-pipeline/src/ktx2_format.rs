//! Single source of truth for KTX2 v2.0 `VkFormat` ↔ `GpuTextureFormat` / `PixelFormat` /
//! `texture_compressor::Format` mappings and Khronos Basic Data Format Descriptor (DFD)
//! serialization & parsing.
//!
//! Shared symmetrically by `encode.rs`, `unpack.rs`, and `publish.rs` so encoder, cache header
//! inspection, and unpacker never drift apart.

use tex_packer_core::{ColorSpace, GpuTextureFormat, PixelFormat};
use texture_compressor::Format as TcFormat;

/// Standard 12-byte KTX2 file signature.
pub(crate) const KTX2_IDENTIFIER: [u8; 12] = [
    0xAB, 0x4B, 0x54, 0x58, 0x20, 0x32, 0x30, 0xBB, 0x0D, 0x0A, 0x1A, 0x0A,
];

/// Parsed Khronos Basic DFD transfer & alpha flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ktx2DfdFlags {
    pub color_model: u8,
    pub color_space: ColorSpace,
    pub premultiplied_alpha: bool,
}

/// Symmetric specification for an uncompressed KTX2 `VkFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ktx2UncompressedSpec {
    pub vk_format: u32,
    pub pixel_format: PixelFormat,
    pub color_space: ColorSpace,
    pub gpu_format: GpuTextureFormat,
    pub type_size: u32,
    pub block_bytes: usize,
}

/// Symmetric specification for a block-compressed BCn KTX2 `VkFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ktx2BcSpec {
    pub vk_format: u32,
    pub gpu_format: GpuTextureFormat,
    pub block_bytes: usize,
}

/// Resolves the uncompressed KTX2 format descriptor for `(fmt, cs)`.
pub(crate) fn uncompressed_spec_for(fmt: PixelFormat, cs: ColorSpace) -> Ktx2UncompressedSpec {
    let vk_format = match (fmt, cs) {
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
        (PixelFormat::R16, _) => 70,                // VK_FORMAT_R16_UNORM
        (PixelFormat::Rgba16, _) => 91,             // VK_FORMAT_R16G16B16A16_UNORM
        (PixelFormat::Rgba16F, _) => 97,            // VK_FORMAT_R16G16B16A16_SFLOAT
    };
    let effective_cs = if fmt.is_float() || fmt == PixelFormat::R16 {
        ColorSpace::Linear
    } else {
        cs
    };
    Ktx2UncompressedSpec {
        vk_format,
        pixel_format: fmt,
        color_space: effective_cs,
        gpu_format: GpuTextureFormat::from_uncompressed(fmt, effective_cs),
        type_size: if fmt.is_high_precision() { 2 } else { 1 },
        block_bytes: fmt.bytes_per_pixel(),
    }
}

/// Inverse lookup from a KTX2 header `vk_format` + optional parsed DFD flags to [`Ktx2UncompressedSpec`].
///
/// Honors `KHR_DF_TRANSFER_SRGB` from the DFD for 16-bit UNORM formats (`VK_FORMAT_R16G16B16A16_UNORM`)
/// where Vulkan has no separate `_SRGB` enum variant.
pub(crate) fn uncompressed_spec_from_vk(
    vk_format: u32,
    dfd_flags: Option<Ktx2DfdFlags>,
) -> Option<Ktx2UncompressedSpec> {
    let dfd_cs = dfd_flags.map(|f| f.color_space);
    let (fmt, cs) = match vk_format {
        9 => (PixelFormat::R8, ColorSpace::Linear),
        15 => (PixelFormat::R8, ColorSpace::Srgb),
        16 => (PixelFormat::Rg8, ColorSpace::Linear),
        22 => (PixelFormat::Rg8, ColorSpace::Srgb),
        23 => (PixelFormat::Rgb8, ColorSpace::Linear),
        29 => (PixelFormat::Rgb8, ColorSpace::Srgb),
        37 => (PixelFormat::Rgba8, ColorSpace::Linear),
        43 => (PixelFormat::Rgba8, ColorSpace::Srgb),
        44 => (PixelFormat::Bgra8, ColorSpace::Linear),
        50 => (PixelFormat::Bgra8, ColorSpace::Srgb),
        70 => (PixelFormat::R16, ColorSpace::Linear),
        91 => (PixelFormat::Rgba16, dfd_cs.unwrap_or(ColorSpace::Linear)),
        97 => (PixelFormat::Rgba16F, ColorSpace::Linear),
        _ => return None,
    };
    Some(uncompressed_spec_for(fmt, cs))
}

/// Resolves the block-compressed BCn KTX2 format descriptor for `(bc, cs)`.
pub(crate) fn bc_spec_for(bc: TcFormat, cs: ColorSpace) -> Ktx2BcSpec {
    match (bc, cs) {
        (TcFormat::Bc4, _) => Ktx2BcSpec {
            vk_format: 139, // VK_FORMAT_BC4_UNORM_BLOCK
            gpu_format: GpuTextureFormat::Bc4Unorm,
            block_bytes: 8,
        },
        (TcFormat::Bc5, _) => Ktx2BcSpec {
            vk_format: 141, // VK_FORMAT_BC5_UNORM_BLOCK
            gpu_format: GpuTextureFormat::Bc5Unorm,
            block_bytes: 16,
        },
        (TcFormat::Bc6hUf16, _) => Ktx2BcSpec {
            vk_format: 143, // VK_FORMAT_BC6H_UFLOAT_BLOCK
            gpu_format: GpuTextureFormat::Bc6hUfloat,
            block_bytes: 16,
        },
        (TcFormat::Bc7, ColorSpace::Srgb) => Ktx2BcSpec {
            vk_format: 146, // VK_FORMAT_BC7_SRGB_BLOCK
            gpu_format: GpuTextureFormat::Bc7Srgb,
            block_bytes: 16,
        },
        _ => Ktx2BcSpec {
            vk_format: 145, // VK_FORMAT_BC7_UNORM_BLOCK
            gpu_format: GpuTextureFormat::Bc7Unorm,
            block_bytes: 16,
        },
    }
}

/// Parses the Khronos Basic DFD word 2 (`colorModel`, `transferFunction`, `flags`) from raw KTX2 bytes.
pub(crate) fn parse_ktx2_dfd_flags(
    raw: &[u8],
    dfd_off: usize,
    dfd_len: usize,
) -> Option<Ktx2DfdFlags> {
    // DFD layout: 4-byte totalSize + 24-byte basic descriptor header (word 2 at dfd_off + 12..16).
    if dfd_len < 28 || dfd_off.checked_add(dfd_len).is_none_or(|e| e > raw.len()) {
        return None;
    }
    let w2 = u32::from_le_bytes(raw[dfd_off + 12..dfd_off + 16].try_into().ok()?);
    let color_model = (w2 & 0xFF) as u8;
    let transfer = ((w2 >> 16) & 0xFF) as u8;
    let flags = ((w2 >> 24) & 0xFF) as u8;
    Some(Ktx2DfdFlags {
        color_model,
        color_space: if transfer == 2 {
            ColorSpace::Srgb
        } else {
            ColorSpace::Linear
        },
        premultiplied_alpha: (flags & 1) != 0,
    })
}

/// Inspects a KTX2 header + DFD to determine its concrete [`GpuTextureFormat`] (used for
/// both fresh `toktx` outputs and cached KTX2 blobs without decoding payloads).
pub(crate) fn gpu_format_from_ktx2_bytes(raw: &[u8]) -> Option<GpuTextureFormat> {
    if raw.len() < 80 || raw[..12] != KTX2_IDENTIFIER {
        return None;
    }
    let u32_at = |off: usize| u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
    let vk_format = u32_at(12);
    let dfd_off = u32_at(48) as usize;
    let dfd_len = u32_at(52) as usize;
    let dfd_flags = parse_ktx2_dfd_flags(raw, dfd_off, dfd_len);

    if let Some(uncomp) = uncompressed_spec_from_vk(vk_format, dfd_flags) {
        return Some(uncomp.gpu_format);
    }
    match vk_format {
        0 => {
            // VK_FORMAT_UNDEFINED -> Basis Universal UASTC (KHR_DF_MODEL_UASTC = 166).
            if dfd_flags.is_some_and(|f| f.color_model == 166) {
                Some(GpuTextureFormat::Uastc)
            } else {
                None
            }
        }
        139 => Some(GpuTextureFormat::Bc4Unorm),
        141 => Some(GpuTextureFormat::Bc5Unorm),
        143 => Some(GpuTextureFormat::Bc6hUfloat),
        145 => Some(GpuTextureFormat::Bc7Unorm),
        146 => Some(GpuTextureFormat::Bc7Srgb),
        157 => Some(GpuTextureFormat::Astc4x4Unorm), // VK_FORMAT_ASTC_4x4_UNORM_BLOCK
        158 => Some(GpuTextureFormat::Astc4x4Srgb),  // VK_FORMAT_ASTC_4x4_SRGB_BLOCK
        _ => None,
    }
}

/// Builds a spec-compliant Khronos Basic DFD for an uncompressed KTX2 texture.
pub(crate) fn build_uncompressed_dfd(
    fmt: PixelFormat,
    cs: ColorSpace,
    premultiplied_alpha: bool,
) -> Vec<u8> {
    let channel_ids: &[u8] = match fmt {
        PixelFormat::R8 | PixelFormat::R16 => &[0],
        PixelFormat::Rg8 => &[0, 1],
        PixelFormat::Rgb8 => &[0, 1, 2],
        PixelFormat::Rgba8 | PixelFormat::Rgba16 | PixelFormat::Rgba16F => &[0, 1, 2, 15],
        PixelFormat::Bgra8 => &[2, 1, 0, 15],
    };
    let is_srgb = cs == ColorSpace::Srgb && !fmt.is_float();
    let transfer: u8 = if is_srgb { 2 } else { 1 }; // KHR_DF_TRANSFER_SRGB = 2, LINEAR = 1
    let flags: u8 = if premultiplied_alpha && fmt.has_alpha() {
        1 // KHR_DF_FLAG_ALPHA_PREMULTIPLIED
    } else {
        0
    };
    let bpp = fmt.bytes_per_pixel() as u8;
    let bits_per_ch: u32 = if fmt.is_high_precision() { 16 } else { 8 };
    let is_float = fmt.is_float();

    let block_size: u32 = 24 + 16 * (channel_ids.len() as u32);
    let total_size: u32 = 4 + block_size;

    let mut dfd = Vec::with_capacity(total_size as usize);
    dfd.extend_from_slice(&total_size.to_le_bytes());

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

    for (idx, &ch_id) in channel_ids.iter().enumerate() {
        let bit_offset = (idx as u32) * bits_per_ch;
        let bit_len_minus_1 = bits_per_ch - 1;
        let mut channel_type = ch_id;
        if is_float {
            channel_type |= 0xC0; // FLOAT (0x80) | SIGNED (0x40)
        } else if ch_id == 15 && is_srgb {
            channel_type |= 0x10; // LINEAR alpha inside sRGB format
        }
        let s0 = bit_offset | (bit_len_minus_1 << 16) | ((channel_type as u32) << 24);
        let s1 = 0u32;
        let (s2, s3) = if is_float {
            ((-1.0f32).to_bits(), 1.0f32.to_bits())
        } else if fmt.is_high_precision() {
            (0u32, 65535u32)
        } else {
            (0u32, 255u32)
        };
        for w in [s0, s1, s2, s3] {
            dfd.extend_from_slice(&w.to_le_bytes());
        }
    }

    dfd
}

/// Builds a spec-compliant Khronos Basic DFD for a 4×4 BCn block-compressed KTX2 texture.
pub(crate) fn build_bc_dfd(bc: TcFormat, cs: ColorSpace, premultiplied_alpha: bool) -> Vec<u8> {
    type DfdSample = (u32, u32, u8, u32, u32);
    let (model, block_bytes, samples): (u32, u32, &[DfdSample]) = match bc {
        TcFormat::Bc4 => (131, 8, &[(0, 63, 0, 0, u32::MAX)]),
        TcFormat::Bc5 => (
            132,
            16,
            &[(0, 63, 0, 0, u32::MAX), (64, 63, 1, 0, u32::MAX)],
        ),
        TcFormat::Bc6hUf16 => (133, 16, &[(0, 127, 0x80, 0, 1.0f32.to_bits())]),
        _ => (134, 16, &[(0, 127, 0, 0, u32::MAX)]), // BC7
    };
    let transfer: u32 = if bc == TcFormat::Bc7 && cs == ColorSpace::Srgb {
        2 // KHR_DF_TRANSFER_SRGB
    } else {
        1 // KHR_DF_TRANSFER_LINEAR
    };
    let flags: u32 = if bc == TcFormat::Bc7 && premultiplied_alpha {
        1
    } else {
        0
    };
    let block_size: u32 = 24 + 16 * (samples.len() as u32);
    let total_size: u32 = 4 + block_size;
    let mut dfd = Vec::with_capacity(total_size as usize);
    dfd.extend_from_slice(&total_size.to_le_bytes());

    let w0: u32 = 0;
    let w1: u32 = 2 | (block_size << 16);
    let w2: u32 = model | (1u32 << 8) | (transfer << 16) | (flags << 24);
    let w3: u32 = 3u32 | (3u32 << 8); // 4x4x1x1 block dimension (stored minus 1)
    let w4: u32 = block_bytes;
    let w5: u32 = 0;
    for w in [w0, w1, w2, w3, w4, w5] {
        dfd.extend_from_slice(&w.to_le_bytes());
    }
    for &(bit_off, bit_len_m1, ch_type, lower, upper) in samples {
        let s0 = bit_off | (bit_len_m1 << 16) | ((ch_type as u32) << 24);
        for w in [s0, 0u32, lower, upper] {
            dfd.extend_from_slice(&w.to_le_bytes());
        }
    }
    dfd
}
