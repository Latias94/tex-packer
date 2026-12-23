//! Borrowed and owned row-major pixel surfaces. The origin is the top left, with
//! X increasing right and Y down. Strides and offsets count bytes. Each 16-bit
//! component is stored little-endian. Keep coordinates within the image when
//! accessing individual rows and samples.

use tex_packer_layout::{Extent, Rect};

use crate::error::{Result, TexPackerError};

/// Default per-buffer allocation ceiling (512 MiB) preventing OOM panics on malformed sizes.
pub const DEFAULT_MAX_BUFFER_BYTES: usize = 512 * 1024 * 1024;

/// Pixel memory layout supported by [`PixelView`] and [`PixelBuffer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PixelFormat {
    /// One 8-bit channel, replicated to RGB on read with opaque alpha.
    R8,
    /// Red and green bytes, read with zero blue and opaque alpha.
    Rg8,
    /// Red, green and blue bytes, read with opaque alpha.
    Rgb8,
    /// Red, green, blue and alpha bytes (the default).
    #[default]
    Rgba8,
    /// Blue, green, red and alpha bytes in memory order.
    Bgra8,
    /// 16-bit unsigned normalized single-channel linear data (heightmaps, masks).
    R16,
    /// 16-bit unsigned normalized RGBA (high-precision normals, linear/color data).
    Rgba16,
    /// 16-bit IEEE-754 half-float linear RGBA (HDR emissive maps, lightmaps, EXR/HDR).
    Rgba16F,
}

impl PixelFormat {
    /// Returns the packed byte count for a single pixel.
    #[inline]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::R8 => 1,
            Self::Rg8 | Self::R16 => 2,
            Self::Rgb8 => 3,
            Self::Rgba8 | Self::Bgra8 => 4,
            Self::Rgba16 | Self::Rgba16F => 8,
        }
    }

    /// Returns whether the stored components include alpha.
    #[inline]
    pub const fn has_alpha(self) -> bool {
        matches!(
            self,
            Self::Rgba8 | Self::Bgra8 | Self::Rgba16 | Self::Rgba16F
        )
    }

    /// Returns `true` for 16-bit UNORM and 16-bit float HDR formats (`R16`, `Rgba16`, `Rgba16F`).
    #[inline]
    pub const fn is_high_precision(self) -> bool {
        matches!(self, Self::R16 | Self::Rgba16 | Self::Rgba16F)
    }

    /// Returns `true` for floating-point HDR formats (`Rgba16F`).
    #[inline]
    pub const fn is_float(self) -> bool {
        matches!(self, Self::Rgba16F)
    }

    /// Returns the uppercase layout label, such as `RGBA16F`.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::R8 => "R8",
            Self::Rg8 => "RG8",
            Self::Rgb8 => "RGB8",
            Self::Rgba8 => "RGBA8",
            Self::Bgra8 => "BGRA8",
            Self::R16 => "R16",
            Self::Rgba16 => "RGBA16",
            Self::Rgba16F => "RGBA16F",
        }
    }

    /// Reads one pixel at `byte_offset` in `bytes` normalized into RGBA8 `[r, g, b, a]`
    /// (clamping HDR values into `0..=255`).
    #[inline]
    pub fn read_rgba_u8_at(self, bytes: &[u8], byte_offset: usize) -> [u8; 4] {
        match self {
            Self::R8 => {
                let v = bytes[byte_offset];
                [v, v, v, 255]
            }
            Self::Rg8 => [bytes[byte_offset], bytes[byte_offset + 1], 0, 255],
            Self::Rgb8 => [
                bytes[byte_offset],
                bytes[byte_offset + 1],
                bytes[byte_offset + 2],
                255,
            ],
            Self::Rgba8 => [
                bytes[byte_offset],
                bytes[byte_offset + 1],
                bytes[byte_offset + 2],
                bytes[byte_offset + 3],
            ],
            Self::Bgra8 => [
                bytes[byte_offset + 2],
                bytes[byte_offset + 1],
                bytes[byte_offset],
                bytes[byte_offset + 3],
            ],
            Self::R16 => {
                let v = u16::from_le_bytes([bytes[byte_offset], bytes[byte_offset + 1]]);
                let q = ((v as u32 * 255 + 32768) / 65535) as u8;
                [q, q, q, 255]
            }
            Self::Rgba16 => {
                let r = u16::from_le_bytes([bytes[byte_offset], bytes[byte_offset + 1]]);
                let g = u16::from_le_bytes([bytes[byte_offset + 2], bytes[byte_offset + 3]]);
                let b = u16::from_le_bytes([bytes[byte_offset + 4], bytes[byte_offset + 5]]);
                let a = u16::from_le_bytes([bytes[byte_offset + 6], bytes[byte_offset + 7]]);
                [
                    ((r as u32 * 255 + 32768) / 65535) as u8,
                    ((g as u32 * 255 + 32768) / 65535) as u8,
                    ((b as u32 * 255 + 32768) / 65535) as u8,
                    ((a as u32 * 255 + 32768) / 65535) as u8,
                ]
            }
            Self::Rgba16F => {
                let f = self.read_rgba_f32_at(bytes, byte_offset);
                [
                    (f[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (f[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (f[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (f[3].clamp(0.0, 1.0) * 255.0).round() as u8,
                ]
            }
        }
    }

    /// Reads one pixel at `byte_offset` in `bytes` in floating-point RGBA (`[0.0..=1.0]` for
    /// integer UNORM formats, unrestricted HDR values for [`PixelFormat::Rgba16F`]).
    #[inline]
    pub fn read_rgba_f32_at(self, bytes: &[u8], byte_offset: usize) -> [f32; 4] {
        match self {
            Self::R8 => {
                let v = bytes[byte_offset] as f32 / 255.0;
                [v, v, v, 1.0]
            }
            Self::Rg8 => [
                bytes[byte_offset] as f32 / 255.0,
                bytes[byte_offset + 1] as f32 / 255.0,
                0.0,
                1.0,
            ],
            Self::Rgb8 => [
                bytes[byte_offset] as f32 / 255.0,
                bytes[byte_offset + 1] as f32 / 255.0,
                bytes[byte_offset + 2] as f32 / 255.0,
                1.0,
            ],
            Self::Rgba8 => [
                bytes[byte_offset] as f32 / 255.0,
                bytes[byte_offset + 1] as f32 / 255.0,
                bytes[byte_offset + 2] as f32 / 255.0,
                bytes[byte_offset + 3] as f32 / 255.0,
            ],
            Self::Bgra8 => [
                bytes[byte_offset + 2] as f32 / 255.0,
                bytes[byte_offset + 1] as f32 / 255.0,
                bytes[byte_offset] as f32 / 255.0,
                bytes[byte_offset + 3] as f32 / 255.0,
            ],
            Self::R16 => {
                let v = u16::from_le_bytes([bytes[byte_offset], bytes[byte_offset + 1]]) as f32
                    / 65535.0;
                [v, v, v, 1.0]
            }
            Self::Rgba16 => {
                let r = u16::from_le_bytes([bytes[byte_offset], bytes[byte_offset + 1]]) as f32
                    / 65535.0;
                let g = u16::from_le_bytes([bytes[byte_offset + 2], bytes[byte_offset + 3]]) as f32
                    / 65535.0;
                let b = u16::from_le_bytes([bytes[byte_offset + 4], bytes[byte_offset + 5]]) as f32
                    / 65535.0;
                let a = u16::from_le_bytes([bytes[byte_offset + 6], bytes[byte_offset + 7]]) as f32
                    / 65535.0;
                [r, g, b, a]
            }
            Self::Rgba16F => {
                let r = f16_to_f32(u16::from_le_bytes([
                    bytes[byte_offset],
                    bytes[byte_offset + 1],
                ]));
                let g = f16_to_f32(u16::from_le_bytes([
                    bytes[byte_offset + 2],
                    bytes[byte_offset + 3],
                ]));
                let b = f16_to_f32(u16::from_le_bytes([
                    bytes[byte_offset + 4],
                    bytes[byte_offset + 5],
                ]));
                let a = f16_to_f32(u16::from_le_bytes([
                    bytes[byte_offset + 6],
                    bytes[byte_offset + 7],
                ]));
                [r, g, b, a]
            }
        }
    }

    /// Writes one RGBA8 `[r, g, b, a]` sample at `byte_offset` in `bytes`.
    #[inline]
    pub fn write_rgba_u8_at(self, bytes: &mut [u8], byte_offset: usize, rgba: [u8; 4]) {
        match self {
            Self::R8 => bytes[byte_offset] = rgba[0],
            Self::Rg8 => {
                bytes[byte_offset] = rgba[0];
                bytes[byte_offset + 1] = rgba[1];
            }
            Self::Rgb8 => {
                bytes[byte_offset] = rgba[0];
                bytes[byte_offset + 1] = rgba[1];
                bytes[byte_offset + 2] = rgba[2];
            }
            Self::Rgba8 => bytes[byte_offset..byte_offset + 4].copy_from_slice(&rgba),
            Self::Bgra8 => {
                bytes[byte_offset] = rgba[2];
                bytes[byte_offset + 1] = rgba[1];
                bytes[byte_offset + 2] = rgba[0];
                bytes[byte_offset + 3] = rgba[3];
            }
            Self::R16 => {
                bytes[byte_offset..byte_offset + 2]
                    .copy_from_slice(&(rgba[0] as u16 * 257).to_le_bytes());
            }
            Self::Rgba16 => {
                bytes[byte_offset..byte_offset + 2]
                    .copy_from_slice(&(rgba[0] as u16 * 257).to_le_bytes());
                bytes[byte_offset + 2..byte_offset + 4]
                    .copy_from_slice(&(rgba[1] as u16 * 257).to_le_bytes());
                bytes[byte_offset + 4..byte_offset + 6]
                    .copy_from_slice(&(rgba[2] as u16 * 257).to_le_bytes());
                bytes[byte_offset + 6..byte_offset + 8]
                    .copy_from_slice(&(rgba[3] as u16 * 257).to_le_bytes());
            }
            Self::Rgba16F => {
                bytes[byte_offset..byte_offset + 2]
                    .copy_from_slice(&f32_to_f16(rgba[0] as f32 / 255.0).to_le_bytes());
                bytes[byte_offset + 2..byte_offset + 4]
                    .copy_from_slice(&f32_to_f16(rgba[1] as f32 / 255.0).to_le_bytes());
                bytes[byte_offset + 4..byte_offset + 6]
                    .copy_from_slice(&f32_to_f16(rgba[2] as f32 / 255.0).to_le_bytes());
                bytes[byte_offset + 6..byte_offset + 8]
                    .copy_from_slice(&f32_to_f16(rgba[3] as f32 / 255.0).to_le_bytes());
            }
        }
    }

    /// Writes one floating-point `[r, g, b, a]` sample at `byte_offset` in `bytes`.
    #[inline]
    pub fn write_rgba_f32_at(self, bytes: &mut [u8], byte_offset: usize, rgba: [f32; 4]) {
        let q8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let q16 = |v: f32| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
        match self {
            Self::R8 => bytes[byte_offset] = q8(rgba[0]),
            Self::Rg8 => {
                bytes[byte_offset] = q8(rgba[0]);
                bytes[byte_offset + 1] = q8(rgba[1]);
            }
            Self::Rgb8 => {
                bytes[byte_offset] = q8(rgba[0]);
                bytes[byte_offset + 1] = q8(rgba[1]);
                bytes[byte_offset + 2] = q8(rgba[2]);
            }
            Self::Rgba8 => {
                bytes[byte_offset] = q8(rgba[0]);
                bytes[byte_offset + 1] = q8(rgba[1]);
                bytes[byte_offset + 2] = q8(rgba[2]);
                bytes[byte_offset + 3] = q8(rgba[3]);
            }
            Self::Bgra8 => {
                bytes[byte_offset] = q8(rgba[2]);
                bytes[byte_offset + 1] = q8(rgba[1]);
                bytes[byte_offset + 2] = q8(rgba[0]);
                bytes[byte_offset + 3] = q8(rgba[3]);
            }
            Self::R16 => {
                bytes[byte_offset..byte_offset + 2].copy_from_slice(&q16(rgba[0]).to_le_bytes());
            }
            Self::Rgba16 => {
                bytes[byte_offset..byte_offset + 2].copy_from_slice(&q16(rgba[0]).to_le_bytes());
                bytes[byte_offset + 2..byte_offset + 4]
                    .copy_from_slice(&q16(rgba[1]).to_le_bytes());
                bytes[byte_offset + 4..byte_offset + 6]
                    .copy_from_slice(&q16(rgba[2]).to_le_bytes());
                bytes[byte_offset + 6..byte_offset + 8]
                    .copy_from_slice(&q16(rgba[3]).to_le_bytes());
            }
            Self::Rgba16F => {
                bytes[byte_offset..byte_offset + 2]
                    .copy_from_slice(&f32_to_f16(rgba[0]).to_le_bytes());
                bytes[byte_offset + 2..byte_offset + 4]
                    .copy_from_slice(&f32_to_f16(rgba[1]).to_le_bytes());
                bytes[byte_offset + 4..byte_offset + 6]
                    .copy_from_slice(&f32_to_f16(rgba[2]).to_le_bytes());
                bytes[byte_offset + 6..byte_offset + 8]
                    .copy_from_slice(&f32_to_f16(rgba[3]).to_le_bytes());
            }
        }
    }

    /// Reads packed pixel `pixel_idx` from tightly packed `bytes` normalized into RGBA8.
    #[inline]
    pub fn read_pixel_rgba_u8(self, bytes: &[u8], pixel_idx: usize) -> [u8; 4] {
        self.read_rgba_u8_at(bytes, pixel_idx * self.bytes_per_pixel())
    }

    /// Reads packed pixel `pixel_idx` from tightly packed `bytes` in floating-point RGBA.
    #[inline]
    pub fn read_pixel_rgba_f32(self, bytes: &[u8], pixel_idx: usize) -> [f32; 4] {
        self.read_rgba_f32_at(bytes, pixel_idx * self.bytes_per_pixel())
    }

    /// Writes packed pixel `pixel_idx` into tightly packed `bytes` from RGBA8.
    #[inline]
    pub fn write_pixel_rgba_u8(self, bytes: &mut [u8], pixel_idx: usize, rgba: [u8; 4]) {
        self.write_rgba_u8_at(bytes, pixel_idx * self.bytes_per_pixel(), rgba);
    }

    /// Writes packed pixel `pixel_idx` into tightly packed `bytes` from floating-point RGBA.
    #[inline]
    pub fn write_pixel_rgba_f32(self, bytes: &mut [u8], pixel_idx: usize, rgba: [f32; 4]) {
        self.write_rgba_f32_at(bytes, pixel_idx * self.bytes_per_pixel(), rgba);
    }

    /// Round-trips `rgba` through this pixel format's exact quantization/storage representation.
    #[inline]
    pub fn quantize_rgba_f32(self, rgba: [f32; 4]) -> [f32; 4] {
        let mut cell = [0u8; 8];
        self.write_rgba_f32_at(&mut cell, 0, rgba);
        self.read_rgba_f32_at(&cell, 0)
    }
}

/// Converts an IEEE-754 binary16 (`f16`) bit pattern to `f32` (pure safe Rust, zero deps).
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits >> 15) as u32) << 31;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;
    let f32_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            // Subnormal binary16 -> normalize into binary32.
            let mut m = frac;
            let mut e = 127u32 - 14u32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        // Inf or NaN (preserve quiet NaN payload).
        if frac == 0 {
            sign | (0xFF << 23)
        } else {
            sign | (0xFF << 23) | (frac << 13) | 0x0040_0000
        }
    } else {
        sign | ((exp + (127 - 15)) << 23) | (frac << 13)
    };
    f32::from_bits(f32_bits)
}

/// Converts an `f32` value to IEEE-754 binary16 (`f16`) bit pattern using round-to-nearest-even.
#[inline]
pub fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let frac = bits & 0x007F_FFFF;

    if exp == 255 {
        // Inf or NaN.
        if frac == 0 {
            return sign | 0x7C00;
        }
        return sign | 0x7E00 | ((frac >> 13) as u16);
    }

    let unbiased = exp - 127;
    if unbiased > 15 {
        // Overflow -> +/- infinity.
        return sign | 0x7C00;
    }
    if unbiased < -25 {
        // Strictly below half of the smallest binary16 subnormal (2^-25) -> signed zero.
        return sign;
    }
    if unbiased < -14 {
        // Subnormal binary16 (including unbiased == -25 where (2^-25, 2^-24) rounds up to 0x0001).
        let mant = frac | 0x0080_0000;
        let shift = (-14 - unbiased) as u32 + 13;
        let half = 1u32 << (shift - 1);
        let mask = (1u32 << shift) - 1;
        let rem = mant & mask;
        let mut q = mant >> shift;
        if rem > half || (rem == half && (q & 1) != 0) {
            q += 1;
        }
        return sign | (q as u16);
    }

    // Normal binary16 with round-to-nearest-even.
    let mut half_exp = (unbiased + 15) as u32;
    let mut half_frac = frac >> 13;
    let rem = frac & 0x1FFF;
    if rem > 0x1000 || (rem == 0x1000 && (half_frac & 1) != 0) {
        half_frac += 1;
        if half_frac == 0x0400 {
            half_frac = 0;
            half_exp += 1;
            if half_exp >= 31 {
                return sign | 0x7C00;
            }
        }
    }
    sign | ((half_exp as u16) << 10) | (half_frac as u16)
}

/// Color transfer space for sampling and mipmap filtering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ColorSpace {
    /// sRGB-encoded color, decoded to linear light for filtering.
    #[default]
    Srgb,
    /// Linear samples, including masks, normals and HDR lighting.
    Linear,
}

/// Borrowed, validated 2D pixel surface with explicit row stride.
#[derive(Debug, Clone, Copy)]
pub struct PixelView<'a> {
    bytes: &'a [u8],
    size: Extent,
    stride: usize,
    format: PixelFormat,
    color_space: ColorSpace,
}

impl<'a> PixelView<'a> {
    /// Constructs a validated strided pixel view.
    ///
    /// `stride` is the distance in bytes between successive row starts. Rejects
    /// short strides, arithmetic overflow and slices that cannot hold the last
    /// row. Trailing padding after that row is optional.
    pub fn from_strided(
        size: Extent,
        stride: usize,
        format: PixelFormat,
        color_space: ColorSpace,
        bytes: &'a [u8],
    ) -> Result<Self> {
        let min_row_bytes = (size.width() as usize)
            .checked_mul(format.bytes_per_pixel())
            .ok_or_else(|| TexPackerError::InvalidPixelBuffer {
                reason: "row byte length overflows usize".into(),
            })?;
        if stride < min_row_bytes {
            return Err(TexPackerError::InvalidPixelBuffer {
                reason: format!(
                    "stride ({stride}) is smaller than minimum row bytes ({min_row_bytes})"
                ),
            });
        }
        let h = size.height() as usize;
        let required = if h == 0 {
            0
        } else {
            (h - 1)
                .checked_mul(stride)
                .and_then(|v| v.checked_add(min_row_bytes))
                .ok_or_else(|| TexPackerError::InvalidPixelBuffer {
                    reason: "pixel buffer byte size overflows usize".into(),
                })?
        };
        if bytes.len() < required {
            return Err(TexPackerError::InvalidPixelBuffer {
                reason: format!(
                    "slice length ({}) is smaller than required {required} bytes for {}x{} {:?}",
                    bytes.len(),
                    size.width(),
                    size.height(),
                    format
                ),
            });
        }
        Ok(Self {
            bytes,
            size,
            stride,
            format,
            color_space,
        })
    }

    /// Borrows tightly packed rows. RGB8, RGBA8 and BGRA8 default to sRGB. All other
    /// formats default to linear. Zero dimensions, overflow or short slices fail.
    pub fn from_packed(
        width: u32,
        height: u32,
        format: PixelFormat,
        bytes: &'a [u8],
    ) -> Result<Self> {
        let default_color_space = match format {
            PixelFormat::R8
            | PixelFormat::Rg8
            | PixelFormat::R16
            | PixelFormat::Rgba16
            | PixelFormat::Rgba16F => ColorSpace::Linear,
            PixelFormat::Rgb8 | PixelFormat::Rgba8 | PixelFormat::Bgra8 => ColorSpace::Srgb,
        };
        Self::from_packed_with_color_space(width, height, format, default_color_space, bytes)
    }

    /// Borrows contiguous rows with an explicit transfer space. Returns an error
    /// for zero dimensions, row size overflow or insufficient bytes.
    pub fn from_packed_with_color_space(
        width: u32,
        height: u32,
        format: PixelFormat,
        color_space: ColorSpace,
        bytes: &'a [u8],
    ) -> Result<Self> {
        let size = Extent::new(width, height)?;
        let stride = (width as usize)
            .checked_mul(format.bytes_per_pixel())
            .ok_or_else(|| TexPackerError::InvalidPixelBuffer {
                reason: "row stride overflow".into(),
            })?;
        Self::from_strided(size, stride, format, color_space, bytes)
    }

    /// Borrows tightly packed sRGB RGBA bytes with eight bits per component.
    pub fn from_rgba8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Rgba8, bytes)
    }

    /// Borrows tightly packed sRGB triples with implicit opaque alpha.
    pub fn from_rgb8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Rgb8, bytes)
    }

    /// Borrows one linear byte per pixel, suitable for coverage masks.
    pub fn from_r8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::R8, bytes)
    }

    /// Borrows pairs of linear red and green bytes.
    pub fn from_rg8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Rg8, bytes)
    }

    /// Borrows tightly packed sRGB bytes in blue, green, red, alpha order.
    pub fn from_bgra8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Bgra8, bytes)
    }

    /// Borrows one little-endian linear UNORM16 sample per pixel.
    pub fn from_r16(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::R16, bytes)
    }

    /// Borrows four little-endian linear UNORM16 components per pixel.
    pub fn from_rgba16(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Rgba16, bytes)
    }

    /// Borrows linear HDR pixels, each stored as four little-endian binary16 values.
    ///
    /// ```
    /// use tex_packer_core::{PixelView, f32_to_f16};
    ///
    /// let bytes: Vec<_> = [2.0, 0.5, 0.0, 1.0].into_iter()
    ///     .flat_map(|v| f32_to_f16(v).to_le_bytes())
    ///     .collect();
    /// let light = PixelView::from_rgba16f(1, 1, &bytes)?;
    /// assert_eq!(light.pixel_rgba_f32(0, 0)[0], 2.0);
    /// # Ok::<(), tex_packer_core::TexPackerError>(())
    /// ```
    pub fn from_rgba16f(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Rgba16F, bytes)
    }

    /// Changes the color-space label without converting pixel values.
    #[inline]
    pub const fn with_color_space(mut self, color_space: ColorSpace) -> Self {
        self.color_space = color_space;
        self
    }

    /// Borrows an RGBA image as sRGB without copying its pixels.
    #[cfg(feature = "image")]
    pub fn from_rgba_image(img: &'a image::RgbaImage) -> Result<Self> {
        Self::from_rgba8(img.width(), img.height(), img.as_raw())
    }

    /// Borrows an RGB image as sRGB without copying its pixels.
    #[cfg(feature = "image")]
    pub fn from_rgb_image(img: &'a image::RgbImage) -> Result<Self> {
        Self::from_rgb8(img.width(), img.height(), img.as_raw())
    }

    /// Borrows a grayscale image as a linear R8 surface.
    #[cfg(feature = "image")]
    pub fn from_gray_image(img: &'a image::GrayImage) -> Result<Self> {
        Self::from_r8(img.width(), img.height(), img.as_raw())
    }

    /// Returns the surface dimensions in pixels.
    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    /// Returns the number of pixels per row.
    #[inline]
    pub const fn width(&self) -> u32 {
        self.size.width()
    }

    /// Returns the number of pixel rows.
    #[inline]
    pub const fn height(&self) -> u32 {
        self.size.height()
    }

    /// Returns the byte distance between row starts, including any padding.
    #[inline]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    /// Returns the component order and precision in memory.
    #[inline]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    /// Returns the transfer space associated with these samples.
    #[inline]
    pub const fn color_space(&self) -> ColorSpace {
        self.color_space
    }

    /// Returns the original slice, including padding and any trailing bytes.
    #[inline]
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Returns the packed byte slice for row `y` (exact width * bpp, excluding trailing stride padding).
    #[inline]
    pub fn row(&self, y: u32) -> &'a [u8] {
        let start = y as usize * self.stride;
        let len = self.size.width() as usize * self.format.bytes_per_pixel();
        &self.bytes[start..start + len]
    }

    /// Reads pixel `(x, y)` normalized into RGBA8 `[r, g, b, a]` (clamping HDR values into `0..=255`).
    #[inline]
    pub fn pixel_rgba(&self, x: u32, y: u32) -> [u8; 4] {
        let off = y as usize * self.stride + x as usize * self.format.bytes_per_pixel();
        self.format.read_rgba_u8_at(self.bytes, off)
    }

    /// Reads pixel `(x, y)` in full floating-point precision (`[0.0..=1.0]` for integer UNORM
    /// formats, and unrestricted HDR values for [`PixelFormat::Rgba16F`]).
    #[inline]
    pub fn pixel_rgba_f32(&self, x: u32, y: u32) -> [f32; 4] {
        let off = y as usize * self.stride + x as usize * self.format.bytes_per_pixel();
        self.format.read_rgba_f32_at(self.bytes, off)
    }

    /// Reads the alpha channel of pixel `(x, y)` in normalized `f32` (`1.0` for formats without alpha).
    #[inline]
    pub fn pixel_alpha_f32(&self, x: u32, y: u32) -> f32 {
        match self.format {
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => {
                let off = y as usize * self.stride + x as usize * 4;
                self.bytes[off + 3] as f32 / 255.0
            }
            PixelFormat::Rgba16 => {
                let off = y as usize * self.stride + x as usize * 8;
                let a = u16::from_le_bytes([self.bytes[off + 6], self.bytes[off + 7]]);
                a as f32 / 65535.0
            }
            PixelFormat::Rgba16F => {
                let off = y as usize * self.stride + x as usize * 8;
                f16_to_f32(u16::from_le_bytes([
                    self.bytes[off + 6],
                    self.bytes[off + 7],
                ]))
            }
            PixelFormat::R8 | PixelFormat::Rg8 | PixelFormat::Rgb8 | PixelFormat::R16 => 1.0,
        }
    }

    /// Returns `true` when pixel `(x, y)` has alpha strictly exceeding `threshold` (`0..=255`).
    ///
    /// Preserves native 16-bit and `f16` alpha precision so tiny non-zero alpha values
    /// (such as `1/65535` or `1e-4`) are not lost to 8-bit quantization.
    #[inline]
    pub fn alpha_exceeds_threshold(&self, x: u32, y: u32, threshold: u8) -> bool {
        match self.format {
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => {
                let off = y as usize * self.stride + x as usize * 4;
                self.bytes[off + 3] > threshold
            }
            PixelFormat::Rgba16 => {
                let off = y as usize * self.stride + x as usize * 8;
                let a = u16::from_le_bytes([self.bytes[off + 6], self.bytes[off + 7]]);
                a > (threshold as u16) * 257
            }
            PixelFormat::Rgba16F => {
                let a = self.pixel_alpha_f32(x, y);
                a.is_finite() && a > threshold as f32 / 255.0
            }
            PixelFormat::R8 | PixelFormat::Rg8 | PixelFormat::Rgb8 | PixelFormat::R16 => {
                threshold < 255
            }
        }
    }

    /// Reads the alpha channel of pixel `(x, y)` quantized to `0..=255` (returns `255` for formats without alpha).
    #[inline]
    pub fn pixel_alpha(&self, x: u32, y: u32) -> u8 {
        match self.format {
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => {
                let off = y as usize * self.stride + x as usize * 4;
                self.bytes[off + 3]
            }
            PixelFormat::Rgba16 => {
                let off = y as usize * self.stride + x as usize * 8;
                let a = u16::from_le_bytes([self.bytes[off + 6], self.bytes[off + 7]]);
                ((a as u32 * 255 + 32768) / 65535) as u8
            }
            PixelFormat::Rgba16F => {
                let off = y as usize * self.stride + x as usize * 8;
                let a = f16_to_f32(u16::from_le_bytes([
                    self.bytes[off + 6],
                    self.bytes[off + 7],
                ]));
                (a.clamp(0.0, 1.0) * 255.0).round() as u8
            }
            PixelFormat::R8 | PixelFormat::Rg8 | PixelFormat::Rgb8 | PixelFormat::R16 => 255,
        }
    }
}

/// Owned tightly-packed pixel buffer with checked allocation guards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PixelBuffer {
    bytes: Vec<u8>,
    size: Extent,
    format: PixelFormat,
    color_space: ColorSpace,
}

impl PixelBuffer {
    /// Allocates a zero-initialized buffer, failing cleanly if bytes exceed `max_bytes`.
    pub fn new_zeroed(
        size: Extent,
        format: PixelFormat,
        color_space: ColorSpace,
        max_bytes: usize,
    ) -> Result<Self> {
        let requested = size.area() * format.bytes_per_pixel() as u128;
        if requested > max_bytes as u128 {
            return Err(TexPackerError::AllocationLimitExceeded {
                requested,
                limit: max_bytes,
            });
        }
        let len =
            usize::try_from(requested).map_err(|_| TexPackerError::AllocationLimitExceeded {
                requested,
                limit: max_bytes,
            })?;
        Ok(Self {
            bytes: vec![0u8; len],
            size,
            format,
            color_space,
        })
    }

    /// Allocates a buffer filled with `fill_rgba` converted to `format`.
    pub fn new_filled(
        size: Extent,
        format: PixelFormat,
        color_space: ColorSpace,
        fill_rgba: [u8; 4],
        max_bytes: usize,
    ) -> Result<Self> {
        let mut buf = Self::new_zeroed(size, format, color_space, max_bytes)?;
        if fill_rgba != [0, 0, 0, 0] {
            buf.fill_rgba(fill_rgba);
        }
        Ok(buf)
    }

    /// Takes ownership of packed rows. The byte length must exactly equal
    /// `width * height * format.bytes_per_pixel()` without overflow.
    pub fn from_raw(
        size: Extent,
        format: PixelFormat,
        color_space: ColorSpace,
        bytes: Vec<u8>,
    ) -> Result<Self> {
        let expected = (size.width() as usize)
            .checked_mul(size.height() as usize)
            .and_then(|p| p.checked_mul(format.bytes_per_pixel()))
            .ok_or_else(|| TexPackerError::InvalidPixelBuffer {
                reason: "pixel buffer byte size overflows usize".into(),
            })?;
        if bytes.len() != expected {
            return Err(TexPackerError::InvalidPixelBuffer {
                reason: format!("expected {expected} bytes, got {}", bytes.len()),
            });
        }
        Ok(Self {
            bytes,
            size,
            format,
            color_space,
        })
    }

    /// Copies an image into packed storage, converting float input to linear binary16
    /// and preserving 16-bit integer precision. Rejects zero-sized images.
    #[cfg(feature = "image")]
    pub fn from_dynamic_image(img: &image::DynamicImage, color_space: ColorSpace) -> Result<Self> {
        let size = Extent::new(img.width(), img.height())?;
        match img {
            image::DynamicImage::ImageLuma8(g) => {
                Self::from_raw(size, PixelFormat::R8, color_space, g.as_raw().clone())
            }
            image::DynamicImage::ImageRgb8(rgb) => {
                Self::from_raw(size, PixelFormat::Rgb8, color_space, rgb.as_raw().clone())
            }
            image::DynamicImage::ImageRgba8(rgba) => {
                Self::from_raw(size, PixelFormat::Rgba8, color_space, rgba.as_raw().clone())
            }
            image::DynamicImage::ImageLuma16(g16) => {
                let mut raw = Vec::with_capacity(g16.as_raw().len() * 2);
                for &v in g16.as_raw() {
                    raw.extend_from_slice(&v.to_le_bytes());
                }
                Self::from_raw(size, PixelFormat::R16, ColorSpace::Linear, raw)
            }
            image::DynamicImage::ImageLumaA16(la16) => {
                let mut raw = Vec::with_capacity((la16.as_raw().len() / 2) * 8);
                for px in la16.as_raw().as_chunks::<2>().0 {
                    let l = px[0].to_le_bytes();
                    let a = px[1].to_le_bytes();
                    raw.extend_from_slice(&l);
                    raw.extend_from_slice(&l);
                    raw.extend_from_slice(&l);
                    raw.extend_from_slice(&a);
                }
                Self::from_raw(size, PixelFormat::Rgba16, color_space, raw)
            }
            image::DynamicImage::ImageRgba16(rgba16) => {
                let mut raw = Vec::with_capacity(rgba16.as_raw().len() * 2);
                for &v in rgba16.as_raw() {
                    raw.extend_from_slice(&v.to_le_bytes());
                }
                Self::from_raw(size, PixelFormat::Rgba16, color_space, raw)
            }
            image::DynamicImage::ImageRgb16(rgb16) => {
                let mut raw = Vec::with_capacity((rgb16.as_raw().len() / 3) * 8);
                for px in rgb16.as_raw().as_chunks::<3>().0 {
                    raw.extend_from_slice(&px[0].to_le_bytes());
                    raw.extend_from_slice(&px[1].to_le_bytes());
                    raw.extend_from_slice(&px[2].to_le_bytes());
                    raw.extend_from_slice(&u16::MAX.to_le_bytes());
                }
                Self::from_raw(size, PixelFormat::Rgba16, color_space, raw)
            }
            image::DynamicImage::ImageRgba32F(rgba32) => {
                let mut raw = Vec::with_capacity(rgba32.as_raw().len() * 2);
                for &v in rgba32.as_raw() {
                    raw.extend_from_slice(&f32_to_f16(v).to_le_bytes());
                }
                Self::from_raw(size, PixelFormat::Rgba16F, ColorSpace::Linear, raw)
            }
            image::DynamicImage::ImageRgb32F(rgb32) => {
                let one_f16 = f32_to_f16(1.0).to_le_bytes();
                let mut raw = Vec::with_capacity((rgb32.as_raw().len() / 3) * 8);
                for px in rgb32.as_raw().as_chunks::<3>().0 {
                    raw.extend_from_slice(&f32_to_f16(px[0]).to_le_bytes());
                    raw.extend_from_slice(&f32_to_f16(px[1]).to_le_bytes());
                    raw.extend_from_slice(&f32_to_f16(px[2]).to_le_bytes());
                    raw.extend_from_slice(&one_f16);
                }
                Self::from_raw(size, PixelFormat::Rgba16F, ColorSpace::Linear, raw)
            }
            other => {
                let rgba = other.to_rgba8();
                Self::from_raw(size, PixelFormat::Rgba8, color_space, rgba.into_raw())
            }
        }
    }

    /// Copies into RGBA8, quantizing high-precision samples and clamping HDR values.
    #[cfg(feature = "image")]
    pub fn to_rgba_image(&self) -> image::RgbaImage {
        if self.format == PixelFormat::Rgba8 {
            image::RgbaImage::from_raw(self.size.width(), self.size.height(), self.bytes.clone())
                .expect("validated RGBA8 buffer dimensions match")
        } else {
            let mut raw =
                Vec::with_capacity(self.size.width() as usize * self.size.height() as usize * 4);
            let view = self.as_view();
            for y in 0..self.size.height() {
                for x in 0..self.size.width() {
                    raw.extend_from_slice(&view.pixel_rgba(x, y));
                }
            }
            image::RgbaImage::from_raw(self.size.width(), self.size.height(), raw)
                .expect("converted RGBA8 buffer dimensions match")
        }
    }

    /// Overwrites every pixel with the supplied RGBA8 value converted to this format.
    pub fn fill_rgba(&mut self, fill: [u8; 4]) {
        if self.format == PixelFormat::R8 {
            self.bytes.fill(fill[0]);
            return;
        }
        let mut cell = [0u8; 8];
        let bpp = self.format.bytes_per_pixel();
        self.format.write_rgba_u8_at(&mut cell, 0, fill);
        for px in self.bytes.chunks_exact_mut(bpp) {
            px.copy_from_slice(&cell[..bpp]);
        }
    }

    /// Fills every pixel using linear/HDR floating-point RGBA values.
    pub fn fill_rgba_f32(&mut self, fill: [f32; 4]) {
        let mut cell = [0u8; 8];
        let bpp = self.format.bytes_per_pixel();
        self.format.write_rgba_f32_at(&mut cell, 0, fill);
        for px in self.bytes.chunks_exact_mut(bpp) {
            px.copy_from_slice(&cell[..bpp]);
        }
    }

    /// Fills the clamped sub-rectangle `rect` with `fill`, preserving exact format centers
    /// (e.g. `32768` for `Rgba16` / `0.5` for `Rgba16F`) when `is_tangent_normal` is `true`.
    pub fn fill_rect_semantic(&mut self, rect: Rect, fill: [u8; 4], is_tangent_normal: bool) {
        let w = self.width();
        let h = self.height();
        let x0 = rect.x.min(w);
        let y0 = rect.y.min(h);
        let x1 = rect.x.saturating_add(rect.w).min(w);
        let y1 = rect.y.saturating_add(rect.h).min(h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let bpp = self.format.bytes_per_pixel();
        let mut cell = [0u8; 8];
        if is_tangent_normal && self.format.is_high_precision() {
            let f = channel_fill_f32(fill, self.format, true);
            self.format.write_rgba_f32_at(&mut cell, 0, f);
        } else {
            self.format.write_rgba_u8_at(&mut cell, 0, fill);
        }
        let stride = self.stride();
        for y in y0..y1 {
            let row_start = y as usize * stride;
            let row = &mut self.bytes[row_start + x0 as usize * bpp..row_start + x1 as usize * bpp];
            for px in row.chunks_exact_mut(bpp) {
                px.copy_from_slice(&cell[..bpp]);
            }
        }
    }

    pub(crate) fn new_filled_f32(
        size: Extent,
        format: PixelFormat,
        color_space: ColorSpace,
        fill: [f32; 4],
        max_bytes: usize,
    ) -> Result<Self> {
        let mut buf = Self::new_zeroed(size, format, color_space, max_bytes)?;
        buf.fill_rgba_f32(fill);
        Ok(buf)
    }

    /// Allocates a buffer filled with a channel's default RGBA8 value, preserving exact
    /// 32768-centered flat normals (`[32768, 32768, 65535, 65535]`) for `Rgba16` tangent normals.
    pub(crate) fn new_channel_filled(
        size: Extent,
        format: PixelFormat,
        color_space: ColorSpace,
        fill: [u8; 4],
        is_tangent_normal: bool,
        max_bytes: usize,
    ) -> Result<Self> {
        let mut buf = Self::new_zeroed(size, format, color_space, max_bytes)?;
        buf.fill_channel_rgba(fill, is_tangent_normal);
        Ok(buf)
    }

    pub(crate) fn fill_channel_rgba(&mut self, fill: [u8; 4], is_tangent_normal: bool) {
        if is_tangent_normal && self.format.is_high_precision() {
            let f = channel_fill_f32(fill, self.format, true);
            self.fill_rgba_f32(f);
        } else {
            self.fill_rgba(fill);
        }
    }

    /// Borrows the packed pixels as a view without copying.
    #[inline]
    pub fn as_view(&self) -> PixelView<'_> {
        let stride = self.size.width() as usize * self.format.bytes_per_pixel();
        PixelView {
            bytes: &self.bytes,
            size: self.size,
            stride,
            format: self.format,
            color_space: self.color_space,
        }
    }

    /// Returns the surface dimensions in pixels.
    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    /// Returns the number of pixels per row.
    #[inline]
    pub const fn width(&self) -> u32 {
        self.size.width()
    }

    /// Returns the number of pixel rows.
    #[inline]
    pub const fn height(&self) -> u32 {
        self.size.height()
    }

    /// Returns the component order and precision in memory.
    #[inline]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    /// Returns the transfer space associated with these samples.
    #[inline]
    pub const fn color_space(&self) -> ColorSpace {
        self.color_space
    }

    /// Returns the packed row length in bytes.
    #[inline]
    pub fn stride(&self) -> usize {
        self.size.width() as usize * self.format.bytes_per_pixel()
    }

    /// Borrows all packed pixel bytes in row-major order.
    #[inline]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Borrows the packed bytes for in-place editing in the current format.
    #[inline]
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Consumes the surface and returns its packed storage without copying.
    #[inline]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Returns the packed bytes of row `y`. Panics if `y` is outside the image.
    #[inline]
    pub fn row_mut(&mut self, y: u32) -> &mut [u8] {
        let stride = self.stride();
        let start = y as usize * stride;
        &mut self.bytes[start..start + stride]
    }
}

/// Converts an 8-bit `ChannelSpec::default_fill` into normalized `f32` for `format`,
/// keeping 128-centered flat normals aligned to exact format centers (`32768` for `Rgba16`, `0.5` for `Rgba16F`).
#[inline]
pub(crate) fn channel_fill_f32(
    fill: [u8; 4],
    format: PixelFormat,
    is_tangent_normal: bool,
) -> [f32; 4] {
    let raw = [
        fill[0] as f32 / 255.0,
        fill[1] as f32 / 255.0,
        fill[2] as f32 / 255.0,
        fill[3] as f32 / 255.0,
    ];
    if is_tangent_normal {
        let n = crate::compositing::decode_normal_pixel_f32(raw, PixelFormat::Rgba8);
        crate::compositing::encode_normal_pixel_f32(n, raw[3], format)
    } else {
        raw
    }
}
