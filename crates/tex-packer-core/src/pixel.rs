use tex_packer_layout::Extent;

use crate::error::{Result, TexPackerError};

/// Default per-buffer allocation ceiling (512 MiB) preventing OOM panics on malformed sizes.
pub const DEFAULT_MAX_BUFFER_BYTES: usize = 512 * 1024 * 1024;

/// Pixel memory layout supported by [`PixelView`] and [`PixelBuffer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PixelFormat {
    R8,
    Rg8,
    Rgb8,
    #[default]
    Rgba8,
    Bgra8,
}

impl PixelFormat {
    #[inline]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::R8 => 1,
            Self::Rg8 => 2,
            Self::Rgb8 => 3,
            Self::Rgba8 | Self::Bgra8 => 4,
        }
    }

    #[inline]
    pub const fn has_alpha(self) -> bool {
        matches!(self, Self::Rgba8 | Self::Bgra8)
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::R8 => "R8",
            Self::Rg8 => "RG8",
            Self::Rgb8 => "RGB8",
            Self::Rgba8 => "RGBA8",
            Self::Bgra8 => "BGRA8",
        }
    }
}

/// Color transfer space for sampling and mipmap filtering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ColorSpace {
    #[default]
    Srgb,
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

    pub fn from_packed(
        width: u32,
        height: u32,
        format: PixelFormat,
        bytes: &'a [u8],
    ) -> Result<Self> {
        let default_color_space = match format {
            PixelFormat::R8 | PixelFormat::Rg8 => ColorSpace::Linear,
            PixelFormat::Rgb8 | PixelFormat::Rgba8 | PixelFormat::Bgra8 => ColorSpace::Srgb,
        };
        Self::from_packed_with_color_space(width, height, format, default_color_space, bytes)
    }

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

    pub fn from_rgba8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Rgba8, bytes)
    }

    pub fn from_rgb8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Rgb8, bytes)
    }

    pub fn from_r8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::R8, bytes)
    }

    pub fn from_rg8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Rg8, bytes)
    }

    pub fn from_bgra8(width: u32, height: u32, bytes: &'a [u8]) -> Result<Self> {
        Self::from_packed(width, height, PixelFormat::Bgra8, bytes)
    }

    #[inline]
    pub const fn with_color_space(mut self, color_space: ColorSpace) -> Self {
        self.color_space = color_space;
        self
    }

    #[cfg(feature = "image")]
    pub fn from_rgba_image(img: &'a image::RgbaImage) -> Result<Self> {
        Self::from_rgba8(img.width(), img.height(), img.as_raw())
    }

    #[cfg(feature = "image")]
    pub fn from_rgb_image(img: &'a image::RgbImage) -> Result<Self> {
        Self::from_rgb8(img.width(), img.height(), img.as_raw())
    }

    #[cfg(feature = "image")]
    pub fn from_gray_image(img: &'a image::GrayImage) -> Result<Self> {
        Self::from_r8(img.width(), img.height(), img.as_raw())
    }

    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    #[inline]
    pub const fn width(&self) -> u32 {
        self.size.width()
    }

    #[inline]
    pub const fn height(&self) -> u32 {
        self.size.height()
    }

    #[inline]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    #[inline]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    #[inline]
    pub const fn color_space(&self) -> ColorSpace {
        self.color_space
    }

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

    /// Reads pixel `(x, y)` normalized into RGBA8 `[r, g, b, a]`.
    #[inline]
    pub fn pixel_rgba(&self, x: u32, y: u32) -> [u8; 4] {
        let bpp = self.format.bytes_per_pixel();
        let off = y as usize * self.stride + x as usize * bpp;
        match self.format {
            PixelFormat::R8 => {
                let v = self.bytes[off];
                [v, v, v, 255]
            }
            PixelFormat::Rg8 => [self.bytes[off], self.bytes[off + 1], 0, 255],
            PixelFormat::Rgb8 => [
                self.bytes[off],
                self.bytes[off + 1],
                self.bytes[off + 2],
                255,
            ],
            PixelFormat::Rgba8 => [
                self.bytes[off],
                self.bytes[off + 1],
                self.bytes[off + 2],
                self.bytes[off + 3],
            ],
            PixelFormat::Bgra8 => [
                self.bytes[off + 2],
                self.bytes[off + 1],
                self.bytes[off],
                self.bytes[off + 3],
            ],
        }
    }

    /// Reads the alpha channel of pixel `(x, y)` (returns `255` for formats without alpha).
    #[inline]
    pub fn pixel_alpha(&self, x: u32, y: u32) -> u8 {
        match self.format {
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => {
                let off = y as usize * self.stride + x as usize * 4;
                self.bytes[off + 3]
            }
            PixelFormat::R8 | PixelFormat::Rg8 | PixelFormat::Rgb8 => 255,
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
            other => {
                let rgba = other.to_rgba8();
                Self::from_raw(size, PixelFormat::Rgba8, color_space, rgba.into_raw())
            }
        }
    }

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

    pub fn fill_rgba(&mut self, fill: [u8; 4]) {
        match self.format {
            PixelFormat::R8 => self.bytes.fill(fill[0]),
            PixelFormat::Rg8 => {
                for px in self.bytes.as_chunks_mut::<2>().0 {
                    px[0] = fill[0];
                    px[1] = fill[1];
                }
            }
            PixelFormat::Rgb8 => {
                for px in self.bytes.as_chunks_mut::<3>().0 {
                    px[0] = fill[0];
                    px[1] = fill[1];
                    px[2] = fill[2];
                }
            }
            PixelFormat::Rgba8 => {
                for px in self.bytes.as_chunks_mut::<4>().0 {
                    *px = fill;
                }
            }
            PixelFormat::Bgra8 => {
                let bgra = [fill[2], fill[1], fill[0], fill[3]];
                for px in self.bytes.as_chunks_mut::<4>().0 {
                    *px = bgra;
                }
            }
        }
    }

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

    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    #[inline]
    pub const fn width(&self) -> u32 {
        self.size.width()
    }

    #[inline]
    pub const fn height(&self) -> u32 {
        self.size.height()
    }

    #[inline]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    #[inline]
    pub const fn color_space(&self) -> ColorSpace {
        self.color_space
    }

    #[inline]
    pub fn stride(&self) -> usize {
        self.size.width() as usize * self.format.bytes_per_pixel()
    }

    #[inline]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[inline]
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    #[inline]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    #[inline]
    pub fn row_mut(&mut self, y: u32) -> &mut [u8] {
        let stride = self.stride();
        let start = y as usize * stride;
        &mut self.bytes[start..start + stride]
    }
}
