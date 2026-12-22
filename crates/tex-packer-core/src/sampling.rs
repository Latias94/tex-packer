use std::sync::LazyLock;

use tex_packer_layout::{Extent, Spacing};

use crate::channel::ChannelSemantic;
use crate::error::{Result, TexPackerError};
use crate::pixel::{ColorSpace, PixelBuffer, PixelFormat, PixelView};

#[cfg(feature = "serde")]
fn default_true() -> bool {
    true
}

/// Compile-once 256-entry IEC 61966-2-1 sRGB -> linear lookup table.
static SRGB_TO_LINEAR_LUT: LazyLock<[f32; 256]> = LazyLock::new(|| {
    let mut lut = [0.0f32; 256];
    let mut i = 0usize;
    while i < 256 {
        let s = i as f32 / 255.0;
        lut[i] = if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        };
        i += 1;
    }
    lut
});

/// Alpha blending convention for composited textures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlphaMode {
    #[default]
    Straight,
    Premultiplied,
}

/// Strategy used to fill extrusion gutters around placed sprite content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GutterMode {
    /// Repeat border pixels outward (standard GPU bilinear/mip safe mode).
    #[default]
    ClampEdge,
    /// Leave gutters filled with the channel background/transparent color.
    Transparent,
    /// Mirror border pixels outward across the sprite edge.
    Mirror,
}

/// GPU texture sampling and compression-alignment policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SamplingOptions {
    /// Propagate opaque neighbor colors into transparent pixels (`alpha <= bleed_threshold`)
    /// to prevent dark/colored fringes under bilinear or mipmap filtering.
    pub alpha_bleed: bool,
    /// Optional alpha threshold (`0..=255`) separating valid opaque pixels from transparent
    /// background during alpha bleed and secondary-channel alpha masking.
    ///
    /// When `None`, automatically follows `TrimMode::Alpha { threshold, .. }` (or `0` when
    /// `TrimMode::None`).
    #[cfg_attr(feature = "serde", serde(default))]
    pub bleed_threshold: Option<u8>,
    /// When `true` (default), secondary PBR channels (`Normal`, `ORM`, `Emissive`, `Mask`) use
    /// the primary channel's alpha silhouette for masked BFS dilation (when `alpha_bleed` is
    /// enabled) and alpha-weighted mipmap downsampling (when `mip_levels > 1`).
    #[cfg_attr(feature = "serde", serde(default = "default_true"))]
    pub mask_secondary_channels: bool,
    /// Alpha storage convention (`Straight` vs `Premultiplied`).
    pub alpha_mode: AlphaMode,
    /// Number of mipmap levels (`1` = base level only, `> 1` = generate per-sprite mip chain
    /// and enforce sufficient extrusion gutter for the requested LOD range).
    pub mip_levels: u32,
    /// Block alignment in pixels (`1` = pixel, `4` = BCn/ETC/ASTC 4×4, `8` = ASTC 8×8).
    pub block_align: u32,
    /// How extrusion gutter pixels are filled.
    pub gutter_mode: GutterMode,
}

impl Default for SamplingOptions {
    fn default() -> Self {
        Self {
            alpha_bleed: false,
            bleed_threshold: None,
            mask_secondary_channels: true,
            alpha_mode: AlphaMode::Straight,
            mip_levels: 1,
            block_align: 1,
            gutter_mode: GutterMode::ClampEdge,
        }
    }
}

impl SamplingOptions {
    pub fn mipmapped(levels: u32) -> Self {
        Self {
            mip_levels: levels.max(1),
            ..Self::default()
        }
    }

    pub const fn with_alpha_bleed(mut self, enabled: bool) -> Self {
        self.alpha_bleed = enabled;
        self
    }

    pub const fn with_bleed_threshold(mut self, threshold: Option<u8>) -> Self {
        self.bleed_threshold = threshold;
        self
    }

    pub const fn with_mask_secondary_channels(mut self, enabled: bool) -> Self {
        self.mask_secondary_channels = enabled;
        self
    }

    pub const fn with_alpha_mode(mut self, mode: AlphaMode) -> Self {
        self.alpha_mode = mode;
        self
    }

    pub const fn with_block_align(mut self, align: u32) -> Self {
        self.block_align = align;
        self
    }

    pub const fn with_gutter_mode(mut self, mode: GutterMode) -> Self {
        self.gutter_mode = mode;
        self
    }

    /// Maximum number of mipmap levels supported by a 2D page of `size` (`floor(log2(max(w, h))) + 1`).
    #[inline]
    pub const fn max_mip_levels_for(size: Extent) -> u32 {
        let max_dim = if size.width() > size.height() {
            size.width()
        } else {
            size.height()
        };
        32 - max_dim.leading_zeros()
    }

    /// Computes effective physical spacing reconciling user `base` spacing with mipmap
    /// gutter, mip origin alignment, and GPU block-alignment constraints.
    ///
    /// Guarantees:
    /// - `align` is the checked LCM of `base.align`, `self.block_align`, and `2^(mip_levels - 1)` (when `mip_levels > 1`).
    /// - When `mip_levels > 1`, `extrude >= 2^(mip_levels - 1)` (multiple of `2^(mip_levels - 1)`) and
    ///   `gap` is `0` or a multiple of `2 * 2^(mip_levels - 1)`, ensuring every sprite's content origin
    ///   is cleanly aligned on all mip levels and retains at least a 1-texel disjoint gutter at the top mip.
    pub fn effective_spacing(&self, base: Spacing) -> Result<Spacing> {
        if self.mip_levels == 0 || self.mip_levels > 16 {
            return Err(TexPackerError::InvalidSampling {
                reason: format!("mip_levels must be in 1..=16, got {}", self.mip_levels),
            });
        }
        if base.align == 0 || self.block_align == 0 {
            return Err(TexPackerError::InvalidSampling {
                reason: "align and block_align must be >= 1".into(),
            });
        }
        let mut align = checked_lcm_u32(base.align, self.block_align).ok_or_else(|| {
            TexPackerError::InvalidSampling {
                reason: "LCM of spacing.align and block_align overflows u32".into(),
            }
        })?;
        let mut extrude = base.extrude;
        let mut gap = base.gap;

        if self.mip_levels > 1 {
            let mip_align = 1u32 << (self.mip_levels - 1);
            align = checked_lcm_u32(align, mip_align).ok_or_else(|| {
                TexPackerError::InvalidSampling {
                    reason: "alignment combined with mip_levels overflows u32".into(),
                }
            })?;
            extrude = base
                .extrude
                .max(mip_align)
                .checked_next_multiple_of(mip_align)
                .ok_or_else(|| TexPackerError::InvalidSampling {
                    reason: "mip-aligned extrude overflows u32".into(),
                })?;
            if gap > 0 {
                let gap_step =
                    mip_align
                        .checked_mul(2)
                        .ok_or_else(|| TexPackerError::InvalidSampling {
                            reason: "mip-aligned gap step overflows u32".into(),
                        })?;
                gap = gap.checked_next_multiple_of(gap_step).ok_or_else(|| {
                    TexPackerError::InvalidSampling {
                        reason: "mip-aligned gap overflows u32".into(),
                    }
                })?;
            }
        }

        Ok(Spacing {
            border: base.border,
            gap,
            extrude,
            align,
        })
    }
}

fn checked_gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

fn checked_lcm_u32(a: u32, b: u32) -> Option<u32> {
    if a == 0 || b == 0 {
        return None;
    }
    let g = checked_gcd_u32(a, b);
    (a / g).checked_mul(b)
}

/// Reusable scratch allocations for [`alpha_bleed_rgba_with_scratch`] and
/// [`dilate_masked_channel`], avoiding repeated per-sprite / per-mip heap allocations.
#[derive(Debug, Default)]
pub struct BleedScratch {
    filled: Vec<bool>,
    in_queue: Vec<bool>,
    frontier: Vec<u32>,
    next_frontier: Vec<u32>,
    ring_rgba: Vec<(u32, [u8; 4])>,
}

impl BleedScratch {
    pub fn new() -> Self {
        Self::default()
    }

    fn reset(&mut self, total: usize) {
        self.filled.clear();
        self.filled.resize(total, false);
        self.in_queue.clear();
        self.in_queue.resize(total, false);
        self.frontier.clear();
        self.next_frontier.clear();
        self.ring_rgba.clear();
    }
}

/// Propagates RGB from opaque pixels into adjacent `alpha <= threshold` pixels using
/// multi-ring BFS dilation in linear light space (for `ColorSpace::Srgb` buffers) so
/// transparent pixels retain their original alpha while carrying halo-free boundary colors.
/// Supports `Rgba8` and `Bgra8`.
pub fn alpha_bleed_rgba(buf: &mut PixelBuffer, threshold: u8) {
    let mut scratch = BleedScratch::new();
    alpha_bleed_rgba_with_scratch(buf, threshold, &mut scratch);
}

/// Reusable-scratch variant of [`alpha_bleed_rgba`].
pub fn alpha_bleed_rgba_with_scratch(
    buf: &mut PixelBuffer,
    threshold: u8,
    scratch: &mut BleedScratch,
) {
    if !matches!(buf.format(), PixelFormat::Rgba8 | PixelFormat::Bgra8) {
        return;
    }
    let w = buf.width() as usize;
    let h = buf.height() as usize;
    let total = w * h;
    if total <= 1 || total > u32::MAX as usize {
        return;
    }

    let is_srgb = buf.color_space() == ColorSpace::Srgb;
    let lut = &*SRGB_TO_LINEAR_LUT;
    scratch.reset(total);

    let bytes = buf.bytes_mut();
    for idx in 0..total {
        if bytes[idx * 4 + 3] > threshold {
            scratch.filled[idx] = true;
        }
    }

    seed_initial_frontier(w, h, scratch);

    const MAX_RINGS: usize = 16;
    for _ in 0..MAX_RINGS {
        if scratch.frontier.is_empty() {
            break;
        }
        scratch.ring_rgba.clear();
        scratch.next_frontier.clear();

        for &idx_u32 in &scratch.frontier {
            let idx = idx_u32 as usize;
            let x = idx % w;
            let y = idx / w;
            if is_srgb {
                let (mut s0, mut s1, mut s2, mut count) = (0.0f32, 0.0f32, 0.0f32, 0u32);
                visit_filled_neighbors(x, y, w, h, &scratch.filled, |nidx| {
                    let off = nidx * 4;
                    s0 += lut[bytes[off] as usize];
                    s1 += lut[bytes[off + 1] as usize];
                    s2 += lut[bytes[off + 2] as usize];
                    count += 1;
                });
                if count > 0 {
                    let inv = 1.0 / count as f32;
                    scratch.ring_rgba.push((
                        idx_u32,
                        [
                            linear_to_srgb(s0 * inv),
                            linear_to_srgb(s1 * inv),
                            linear_to_srgb(s2 * inv),
                            bytes[idx * 4 + 3],
                        ],
                    ));
                }
            } else {
                let (mut s0, mut s1, mut s2, mut count) = (0u32, 0u32, 0u32, 0u32);
                visit_filled_neighbors(x, y, w, h, &scratch.filled, |nidx| {
                    let off = nidx * 4;
                    s0 += bytes[off] as u32;
                    s1 += bytes[off + 1] as u32;
                    s2 += bytes[off + 2] as u32;
                    count += 1;
                });
                if let Some(r0) = (s0 + count / 2).checked_div(count) {
                    scratch.ring_rgba.push((
                        idx_u32,
                        [
                            r0 as u8,
                            ((s1 + count / 2) / count) as u8,
                            ((s2 + count / 2) / count) as u8,
                            bytes[idx * 4 + 3],
                        ],
                    ));
                }
            }
        }

        for &(idx_u32, px) in &scratch.ring_rgba {
            let idx = idx_u32 as usize;
            let off = idx * 4;
            bytes[off] = px[0];
            bytes[off + 1] = px[1];
            bytes[off + 2] = px[2];
            // Preserve original alpha!
            scratch.filled[idx] = true;
        }

        advance_frontier(w, h, scratch);
    }
}

/// Performs silhouette-masked BFS dilation on any pixel format (`R8`, `Rg8`, `Rgb8`, `Rgba8`, `Bgra8`)
/// using an external 1-byte-per-pixel `alpha_mask` (typically the primary albedo channel's alpha).
///
/// - `ColorSrgb` (e.g. emissive maps): averages neighbor RGB in linear light space and preserves own alpha.
/// - `TangentNormal`: averages decoded unit normals around center `128` (with `+Z` reconstruction for `Rg8`),
///   renormalizes, and preserves own alpha.
/// - `LinearData` (e.g. ORM / height / mask): averages all channels linearly.
pub fn dilate_masked_channel(
    buf: &mut PixelBuffer,
    semantic: ChannelSemantic,
    alpha_mask: &[u8],
    threshold: u8,
    scratch: &mut BleedScratch,
) {
    let w = buf.width() as usize;
    let h = buf.height() as usize;
    let total = w * h;
    if total <= 1 || total > u32::MAX as usize || alpha_mask.len() != total {
        return;
    }

    let fmt = buf.format();
    let bpp = fmt.bytes_per_pixel();
    let lut = &*SRGB_TO_LINEAR_LUT;
    scratch.reset(total);

    for (idx, &a) in alpha_mask.iter().enumerate() {
        if a > threshold {
            scratch.filled[idx] = true;
        }
    }

    seed_initial_frontier(w, h, scratch);

    const MAX_RINGS: usize = 16;
    let bytes = buf.bytes_mut();
    for _ in 0..MAX_RINGS {
        if scratch.frontier.is_empty() {
            break;
        }
        scratch.ring_rgba.clear();
        scratch.next_frontier.clear();

        for &idx_u32 in &scratch.frontier {
            let idx = idx_u32 as usize;
            let x = idx % w;
            let y = idx / w;
            let dst_orig = read_packed_rgba(bytes, idx, fmt, bpp);

            let out = match semantic {
                ChannelSemantic::TangentNormal { .. } => {
                    let (mut nx, mut ny, mut nz, mut count) = (0.0f32, 0.0f32, 0.0f32, 0u32);
                    visit_filled_neighbors(x, y, w, h, &scratch.filled, |nidx| {
                        let p = read_packed_rgba(bytes, nidx, fmt, bpp);
                        let vx = decode_normal_u8(p[0]);
                        let vy = decode_normal_u8(p[1]);
                        let vz = if fmt == PixelFormat::Rg8 {
                            (1.0 - vx * vx - vy * vy).max(0.0).sqrt()
                        } else {
                            decode_normal_u8(p[2])
                        };
                        nx += vx;
                        ny += vy;
                        nz += vz;
                        count += 1;
                    });
                    if count == 0 {
                        continue;
                    }
                    let len = (nx * nx + ny * ny + nz * nz).sqrt();
                    if len > 1e-6 {
                        nx /= len;
                        ny /= len;
                        nz /= len;
                    } else {
                        nx = 0.0;
                        ny = 0.0;
                        nz = 1.0;
                    }
                    [
                        encode_normal_u8(nx),
                        encode_normal_u8(ny),
                        encode_normal_u8(nz),
                        dst_orig[3],
                    ]
                }
                ChannelSemantic::ColorSrgb => {
                    let (mut sr, mut sg, mut sb, mut count) = (0.0f32, 0.0f32, 0.0f32, 0u32);
                    visit_filled_neighbors(x, y, w, h, &scratch.filled, |nidx| {
                        let p = read_packed_rgba(bytes, nidx, fmt, bpp);
                        sr += lut[p[0] as usize];
                        sg += lut[p[1] as usize];
                        sb += lut[p[2] as usize];
                        count += 1;
                    });
                    if count == 0 {
                        continue;
                    }
                    let inv = 1.0 / count as f32;
                    [
                        linear_to_srgb(sr * inv),
                        linear_to_srgb(sg * inv),
                        linear_to_srgb(sb * inv),
                        dst_orig[3],
                    ]
                }
                ChannelSemantic::LinearData => {
                    let (mut sr, mut sg, mut sb, mut sa, mut count) =
                        (0u32, 0u32, 0u32, 0u32, 0u32);
                    visit_filled_neighbors(x, y, w, h, &scratch.filled, |nidx| {
                        let p = read_packed_rgba(bytes, nidx, fmt, bpp);
                        sr += p[0] as u32;
                        sg += p[1] as u32;
                        sb += p[2] as u32;
                        sa += p[3] as u32;
                        count += 1;
                    });
                    let Some(avg_r) = (sr + count / 2).checked_div(count) else {
                        continue;
                    };
                    let half = count / 2;
                    [
                        avg_r as u8,
                        ((sg + half) / count) as u8,
                        ((sb + half) / count) as u8,
                        ((sa + half) / count) as u8,
                    ]
                }
            };

            scratch.ring_rgba.push((idx_u32, out));
        }

        for &(idx_u32, rgba) in &scratch.ring_rgba {
            let idx = idx_u32 as usize;
            write_packed_rgba(bytes, idx, fmt, bpp, rgba);
            scratch.filled[idx] = true;
        }

        advance_frontier(w, h, scratch);
    }
}

fn seed_initial_frontier(w: usize, h: usize, scratch: &mut BleedScratch) {
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if scratch.filled[idx] {
                continue;
            }
            if has_filled_neighbor(x, y, w, h, &scratch.filled) {
                scratch.frontier.push(idx as u32);
                scratch.in_queue[idx] = true;
            }
        }
    }
}

fn advance_frontier(w: usize, h: usize, scratch: &mut BleedScratch) {
    for &(idx_u32, _) in &scratch.ring_rgba {
        let idx = idx_u32 as usize;
        let x = idx % w;
        let y = idx / w;
        for dy in -1isize..=1 {
            let ny = y as isize + dy;
            if ny < 0 || ny >= h as isize {
                continue;
            }
            for dx in -1isize..=1 {
                let nx = x as isize + dx;
                if nx < 0 || nx >= w as isize {
                    continue;
                }
                let nidx = ny as usize * w + nx as usize;
                if !scratch.filled[nidx] && !scratch.in_queue[nidx] {
                    scratch.in_queue[nidx] = true;
                    scratch.next_frontier.push(nidx as u32);
                }
            }
        }
    }
    core::mem::swap(&mut scratch.frontier, &mut scratch.next_frontier);
}

#[inline]
fn visit_filled_neighbors(
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    filled: &[bool],
    mut f: impl FnMut(usize),
) {
    for dy in -1isize..=1 {
        let ny = y as isize + dy;
        if ny < 0 || ny >= h as isize {
            continue;
        }
        for dx in -1isize..=1 {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = x as isize + dx;
            if nx < 0 || nx >= w as isize {
                continue;
            }
            let nidx = ny as usize * w + nx as usize;
            if filled[nidx] {
                f(nidx);
            }
        }
    }
}

#[inline]
fn read_packed_rgba(bytes: &[u8], idx: usize, fmt: PixelFormat, bpp: usize) -> [u8; 4] {
    let off = idx * bpp;
    match fmt {
        PixelFormat::R8 => {
            let v = bytes[off];
            [v, v, v, 255]
        }
        PixelFormat::Rg8 => [bytes[off], bytes[off + 1], 0, 255],
        PixelFormat::Rgb8 => [bytes[off], bytes[off + 1], bytes[off + 2], 255],
        PixelFormat::Rgba8 => [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]],
        PixelFormat::Bgra8 => [bytes[off + 2], bytes[off + 1], bytes[off], bytes[off + 3]],
    }
}

#[inline]
fn write_packed_rgba(bytes: &mut [u8], idx: usize, fmt: PixelFormat, bpp: usize, rgba: [u8; 4]) {
    let off = idx * bpp;
    match fmt {
        PixelFormat::R8 => bytes[off] = rgba[0],
        PixelFormat::Rg8 => {
            bytes[off] = rgba[0];
            bytes[off + 1] = rgba[1];
        }
        PixelFormat::Rgb8 => {
            bytes[off] = rgba[0];
            bytes[off + 1] = rgba[1];
            bytes[off + 2] = rgba[2];
        }
        PixelFormat::Rgba8 => bytes[off..off + 4].copy_from_slice(&rgba),
        PixelFormat::Bgra8 => {
            bytes[off] = rgba[2];
            bytes[off + 1] = rgba[1];
            bytes[off + 2] = rgba[0];
            bytes[off + 3] = rgba[3];
        }
    }
}

fn has_filled_neighbor(x: usize, y: usize, w: usize, h: usize, filled: &[bool]) -> bool {
    for dy in -1isize..=1 {
        let ny = y as isize + dy;
        if ny < 0 || ny >= h as isize {
            continue;
        }
        for dx in -1isize..=1 {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = x as isize + dx;
            if nx < 0 || nx >= w as isize {
                continue;
            }
            if filled[ny as usize * w + nx as usize] {
                return true;
            }
        }
    }
    false
}

/// Converts a straight-alpha `Rgba8` or `Bgra8` buffer to premultiplied alpha.
pub fn premultiply_rgba(buf: &mut PixelBuffer) {
    if !matches!(buf.format(), PixelFormat::Rgba8 | PixelFormat::Bgra8) {
        return;
    }
    let srgb = buf.color_space() == ColorSpace::Srgb;
    for px in buf.bytes_mut().as_chunks_mut::<4>().0 {
        let a = px[3];
        if a == 255 {
            continue;
        }
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            continue;
        }
        let af = a as f32 / 255.0;
        if srgb {
            for c in &mut px[..3] {
                let lin = srgb_to_linear(*c) * af;
                *c = linear_to_srgb(lin);
            }
        } else {
            for c in &mut px[..3] {
                *c = ((*c as u16 * a as u16 + 127) / 255) as u8;
            }
        }
    }
}

/// Premultiplies a single `[r, g, b, a]` fill color using the same sRGB/linear rule as [`premultiply_rgba`].
pub fn premultiply_color(mut px: [u8; 4], color_space: ColorSpace) -> [u8; 4] {
    let a = px[3];
    if a == 255 {
        return px;
    }
    if a == 0 {
        return [0, 0, 0, 0];
    }
    let af = a as f32 / 255.0;
    if color_space == ColorSpace::Srgb {
        for c in &mut px[..3] {
            *c = linear_to_srgb(srgb_to_linear(*c) * af);
        }
    } else {
        for c in &mut px[..3] {
            *c = ((*c as u16 * a as u16 + 127) / 255) as u8;
        }
    }
    px
}

/// Downsamples a pixel view by 2× along both axes (clamped to `>= 1x1`) using exact area-weighted
/// box integration (never dropping the last row/column on odd dimensions!), respecting channel
/// semantic (`ColorSrgb`, `LinearData`, `TangentNormal` including `Rg8` +Z reconstruction).
pub fn downsample_mip(
    src: PixelView<'_>,
    semantic: ChannelSemantic,
    alpha_mode: AlphaMode,
    max_bytes: usize,
) -> Result<PixelBuffer> {
    downsample_sprite_mip_masked(src, semantic, alpha_mode, None, max_bytes, false)
}

/// Variant of [`downsample_mip`] that weights secondary-channel samples (`TangentNormal`,
/// `LinearData`, or secondary `ColorSrgb` such as emissive) by an external primary-channel
/// 1-byte-per-pixel `alpha_mask`, preventing transparent silhouette background colors from
/// bleeding into sprite edges across mip levels.
pub fn downsample_mip_masked(
    src: PixelView<'_>,
    semantic: ChannelSemantic,
    alpha_mode: AlphaMode,
    alpha_mask: &[u8],
    max_bytes: usize,
) -> Result<PixelBuffer> {
    let expected = src.width() as usize * src.height() as usize;
    if alpha_mask.len() != expected {
        return Err(TexPackerError::InvalidPixelBuffer {
            reason: format!(
                "alpha_mask length {} does not match {}x{} ({expected})",
                alpha_mask.len(),
                src.width(),
                src.height()
            ),
        });
    }
    downsample_sprite_mip_masked(
        src,
        semantic,
        alpha_mode,
        Some(alpha_mask),
        max_bytes,
        false,
    )
}

/// Downsamples a 1-byte-per-pixel silhouette alpha mask using the exact same box-integration
/// grid as [`downsample_sprite_mip_masked`].
pub(crate) fn downsample_alpha_mask(
    mask: &[u8],
    sw: u32,
    sh: u32,
    clamp_to_grid: bool,
) -> (Vec<u8>, u32, u32) {
    let size = |v: u32| {
        if clamp_to_grid {
            v.div_ceil(2)
        } else {
            (v / 2).max(1)
        }
    };
    let dst_w = size(sw);
    let dst_h = size(sh);
    let scale_x = if clamp_to_grid {
        2.0
    } else {
        sw as f32 / dst_w as f32
    };
    let scale_y = if clamp_to_grid {
        2.0
    } else {
        sh as f32 / dst_h as f32
    };
    let mut out = vec![0u8; dst_w as usize * dst_h as usize];
    for dy in 0..dst_h {
        let y0 = dy as f32 * scale_y;
        let y1 = (dy + 1) as f32 * scale_y;
        let sy_start = (y0.floor() as u32).min(sh - 1);
        let sy_end = (y1.ceil() as u32).min(sh);
        for dx in 0..dst_w {
            let x0 = dx as f32 * scale_x;
            let x1 = (dx + 1) as f32 * scale_x;
            let sx_start = (x0.floor() as u32).min(sw - 1);
            let sx_end = (x1.ceil() as u32).min(sw);
            let (mut sum, mut w_total) = (0.0f32, 0.0f32);
            for sy in sy_start..sy_end {
                let wy = ((sy + 1) as f32).min(y1) - (sy as f32).max(y0);
                if wy <= 0.0 {
                    continue;
                }
                let row_off = sy as usize * sw as usize;
                for sx in sx_start..sx_end {
                    let wx = ((sx + 1) as f32).min(x1) - (sx as f32).max(x0);
                    let w = wx * wy;
                    if w <= 0.0 {
                        continue;
                    }
                    sum += (mask[row_off + sx as usize] as f32 / 255.0) * w;
                    w_total += w;
                }
            }
            let avg = if w_total > 0.0 {
                (sum / w_total).clamp(0.0, 1.0)
            } else {
                0.0
            };
            out[dy as usize * dst_w as usize + dx as usize] = (avg * 255.0).round() as u8;
        }
    }
    (out, dst_w, dst_h)
}

// A clamped sub-image occupies a fractional footprint on the page. Keep its
// last partial 2x2 cell and normalize the contributing samples in that cell.
// Standalone images retain the original floor-size, full-area resampling.
pub(crate) fn downsample_sprite_mip_masked(
    src: PixelView<'_>,
    semantic: ChannelSemantic,
    alpha_mode: AlphaMode,
    alpha_mask: Option<&[u8]>,
    max_bytes: usize,
    clamp_to_grid: bool,
) -> Result<PixelBuffer> {
    let size = |v: u32| {
        if clamp_to_grid {
            v.div_ceil(2)
        } else {
            (v / 2).max(1)
        }
    };
    let dst_w = size(src.width());
    let dst_h = size(src.height());
    let dst_size = Extent::new(dst_w, dst_h)?;
    let mut dst =
        PixelBuffer::new_zeroed(dst_size, src.format(), semantic.color_space(), max_bytes)?;

    let sw = src.width();
    let sh = src.height();
    let src_fmt = src.format();
    let scale_x = if clamp_to_grid {
        2.0
    } else {
        sw as f32 / dst_w as f32
    };
    let scale_y = if clamp_to_grid {
        2.0
    } else {
        sh as f32 / dst_h as f32
    };
    let mask_opt = alpha_mask.filter(|m| m.len() == sw as usize * sh as usize);

    for dy in 0..dst_h {
        let y0 = dy as f32 * scale_y;
        let y1 = (dy + 1) as f32 * scale_y;
        let sy_start = (y0.floor() as u32).min(sh - 1);
        let sy_end = (y1.ceil() as u32).min(sh);

        for dx in 0..dst_w {
            let x0 = dx as f32 * scale_x;
            let x1 = (dx + 1) as f32 * scale_x;
            let sx_start = (x0.floor() as u32).min(sw - 1);
            let sx_end = (x1.ceil() as u32).min(sw);

            let out_rgba = match semantic {
                ChannelSemantic::TangentNormal { .. } => {
                    let (mut nx_m, mut ny_m, mut nz_m, mut w_masked) =
                        (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    let (mut nx_u, mut ny_u, mut nz_u, mut sum_a, mut w_total) =
                        (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    for sy in sy_start..sy_end {
                        let wy = ((sy + 1) as f32).min(y1) - (sy as f32).max(y0);
                        if wy <= 0.0 {
                            continue;
                        }
                        let row_off = sy as usize * sw as usize;
                        for sx in sx_start..sx_end {
                            let wx = ((sx + 1) as f32).min(x1) - (sx as f32).max(x0);
                            let w = wx * wy;
                            if w <= 0.0 {
                                continue;
                            }
                            let p = src.pixel_rgba(sx, sy);
                            let vx = decode_normal_u8(p[0]);
                            let vy = decode_normal_u8(p[1]);
                            // For RG8 normal maps, reconstruct positive-hemisphere Z instead of reading B=0 as -1!
                            let vz = if src_fmt == PixelFormat::Rg8 {
                                (1.0 - vx * vx - vy * vy).max(0.0).sqrt()
                            } else {
                                decode_normal_u8(p[2])
                            };
                            nx_u += vx * w;
                            ny_u += vy * w;
                            nz_u += vz * w;
                            sum_a += (p[3] as f32 / 255.0) * w;
                            w_total += w;
                            if let Some(mask) = mask_opt {
                                let mw = w * (mask[row_off + sx as usize] as f32 / 255.0);
                                nx_m += vx * mw;
                                ny_m += vy * mw;
                                nz_m += vz * mw;
                                w_masked += mw;
                            }
                        }
                    }
                    let (mut nx, mut ny, mut nz) = if w_masked > 1e-6 {
                        (nx_m, ny_m, nz_m)
                    } else {
                        (nx_u, ny_u, nz_u)
                    };
                    let len = (nx * nx + ny * ny + nz * nz).sqrt();
                    if len > 1e-6 {
                        nx /= len;
                        ny /= len;
                        nz /= len;
                    } else {
                        nx = 0.0;
                        ny = 0.0;
                        nz = 1.0;
                    }
                    let avg_a = if w_total > 0.0 {
                        (sum_a / w_total).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    [
                        encode_normal_u8(nx),
                        encode_normal_u8(ny),
                        encode_normal_u8(nz),
                        (avg_a * 255.0).round() as u8,
                    ]
                }
                ChannelSemantic::LinearData => {
                    // When primary alpha mask is provided, weight by primary alpha with
                    // clean fallback to unweighted area average in fully transparent regions.
                    let (mut sr_m, mut sg_m, mut sb_m, mut sa_m, mut w_masked) =
                        (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    let (mut sr_u, mut sg_u, mut sb_u, mut sa_u, mut w_total) =
                        (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    for sy in sy_start..sy_end {
                        let wy = ((sy + 1) as f32).min(y1) - (sy as f32).max(y0);
                        if wy <= 0.0 {
                            continue;
                        }
                        let row_off = sy as usize * sw as usize;
                        for sx in sx_start..sx_end {
                            let wx = ((sx + 1) as f32).min(x1) - (sx as f32).max(x0);
                            let w = wx * wy;
                            if w <= 0.0 {
                                continue;
                            }
                            let p = src.pixel_rgba(sx, sy);
                            let r = p[0] as f32 / 255.0;
                            let g = p[1] as f32 / 255.0;
                            let b = p[2] as f32 / 255.0;
                            let a = p[3] as f32 / 255.0;
                            sr_u += r * w;
                            sg_u += g * w;
                            sb_u += b * w;
                            sa_u += a * w;
                            w_total += w;
                            if let Some(mask) = mask_opt {
                                let mw = w * (mask[row_off + sx as usize] as f32 / 255.0);
                                sr_m += r * mw;
                                sg_m += g * mw;
                                sb_m += b * mw;
                                sa_m += a * mw;
                                w_masked += mw;
                            }
                        }
                    }
                    let (sr, sg, sb, sa, inv) = if w_masked > 1e-6 {
                        (sr_m, sg_m, sb_m, sa_m, 1.0 / w_masked)
                    } else if w_total > 0.0 {
                        (sr_u, sg_u, sb_u, sa_u, 1.0 / w_total)
                    } else {
                        (0.0, 0.0, 0.0, 0.0, 0.0)
                    };
                    [
                        ((sr * inv).clamp(0.0, 1.0) * 255.0).round() as u8,
                        ((sg * inv).clamp(0.0, 1.0) * 255.0).round() as u8,
                        ((sb * inv).clamp(0.0, 1.0) * 255.0).round() as u8,
                        ((sa * inv).clamp(0.0, 1.0) * 255.0).round() as u8,
                    ]
                }
                ChannelSemantic::ColorSrgb => {
                    let (mut sr, mut sg, mut sb, mut sa, mut w_area, mut w_rgb) =
                        (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    let (mut sr_u, mut sg_u, mut sb_u) = (0.0f32, 0.0f32, 0.0f32);
                    for sy in sy_start..sy_end {
                        let wy = ((sy + 1) as f32).min(y1) - (sy as f32).max(y0);
                        if wy <= 0.0 {
                            continue;
                        }
                        let row_off = sy as usize * sw as usize;
                        for sx in sx_start..sx_end {
                            let wx = ((sx + 1) as f32).min(x1) - (sx as f32).max(x0);
                            let area_w = wx * wy;
                            if area_w <= 0.0 {
                                continue;
                            }
                            let p = src.pixel_rgba(sx, sy);
                            let a = p[3] as f32 / 255.0;
                            sa += a * area_w;
                            w_area += area_w;

                            let lr = srgb_to_linear(p[0]);
                            let lg = srgb_to_linear(p[1]);
                            let lb = srgb_to_linear(p[2]);
                            sr_u += lr * area_w;
                            sg_u += lg * area_w;
                            sb_u += lb * area_w;

                            let rgb_w = if let Some(mask) = mask_opt {
                                area_w * (mask[row_off + sx as usize] as f32 / 255.0)
                            } else {
                                match alpha_mode {
                                    AlphaMode::Straight => area_w * a,
                                    AlphaMode::Premultiplied => area_w,
                                }
                            };
                            sr += lr * rgb_w;
                            sg += lg * rgb_w;
                            sb += lb * rgb_w;
                            w_rgb += rgb_w;
                        }
                    }
                    let avg_a = if w_area > 0.0 {
                        (sa / w_area).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let (ar, ag, ab) = if w_rgb > 1e-6 {
                        (
                            (sr / w_rgb).clamp(0.0, 1.0),
                            (sg / w_rgb).clamp(0.0, 1.0),
                            (sb / w_rgb).clamp(0.0, 1.0),
                        )
                    } else if mask_opt.is_some() && w_area > 0.0 {
                        (
                            (sr_u / w_area).clamp(0.0, 1.0),
                            (sg_u / w_area).clamp(0.0, 1.0),
                            (sb_u / w_area).clamp(0.0, 1.0),
                        )
                    } else {
                        (0.0, 0.0, 0.0)
                    };
                    [
                        linear_to_srgb(ar),
                        linear_to_srgb(ag),
                        linear_to_srgb(ab),
                        (avg_a * 255.0).round() as u8,
                    ]
                }
            };

            let dst_fmt = dst.format();
            write_pixel(dst.row_mut(dy), dx as usize, dst_fmt, out_rgba);
        }
    }

    Ok(dst)
}

#[inline]
fn write_pixel(row: &mut [u8], x: usize, format: PixelFormat, rgba: [u8; 4]) {
    let bpp = format.bytes_per_pixel();
    let off = x * bpp;
    match format {
        PixelFormat::R8 => row[off] = rgba[0],
        PixelFormat::Rg8 => {
            row[off] = rgba[0];
            row[off + 1] = rgba[1];
        }
        PixelFormat::Rgb8 => {
            row[off] = rgba[0];
            row[off + 1] = rgba[1];
            row[off + 2] = rgba[2];
        }
        PixelFormat::Rgba8 => row[off..off + 4].copy_from_slice(&rgba),
        PixelFormat::Bgra8 => {
            row[off] = rgba[2];
            row[off + 1] = rgba[1];
            row[off + 2] = rgba[0];
            row[off + 3] = rgba[3];
        }
    }
}

#[inline]
fn decode_normal_u8(v: u8) -> f32 {
    ((v as f32 - 128.0) / 127.0).clamp(-1.0, 1.0)
}

#[inline]
fn encode_normal_u8(v: f32) -> u8 {
    (v.clamp(-1.0, 1.0) * 127.0 + 128.0)
        .round()
        .clamp(0.0, 255.0) as u8
}

#[inline]
fn srgb_to_linear(v: u8) -> f32 {
    SRGB_TO_LINEAR_LUT[v as usize]
}

#[inline]
fn linear_to_srgb(l: f32) -> u8 {
    let l = l.clamp(0.0, 1.0);
    let s = if l <= 0.0031308 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    (s.clamp(0.0, 1.0) * 255.0).round() as u8
}
