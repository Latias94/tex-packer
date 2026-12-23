//! Filtering and gutter policies for atlas textures. Compute [`SamplingOptions::effective_spacing`]
//! before layout so each mip level retains a separate border around each sprite.
//! By default only the base level is rendered, with straight alpha and clamped edges.

use std::sync::LazyLock;

use tex_packer_layout::{Extent, Rect, Spacing};

use crate::channel::ChannelSemantic;
use crate::compositing::{
    decode_normal_pixel_f32, decode_normal_u8_vec, encode_normal_pixel_f32, encode_normal_u8_rgba,
};
use crate::error::{Result, TexPackerError};
use crate::pixel::{ColorSpace, PixelBuffer, PixelFormat, PixelView};

/// Maximum BFS dilation rings for alpha bleeding and masked secondary-channel dilation.
const MAX_BLEED_RINGS: usize = 16;

/// Internal mask view allowing either public 8-bit masks or full-precision `f32` masks
/// without losing sub-1/255 alpha coverage on `Rgba16` / `Rgba16F` primary channels.
#[derive(Clone, Copy)]
pub(crate) enum AlphaMaskRef<'a> {
    U8(&'a [u8]),
    F32(&'a [f32]),
    View(PixelView<'a>),
}

impl<'a> AlphaMaskRef<'a> {
    #[inline]
    fn len(self) -> usize {
        match self {
            Self::U8(s) => s.len(),
            Self::F32(s) => s.len(),
            Self::View(view) => view.width() as usize * view.height() as usize,
        }
    }

    #[inline]
    fn weight(self, idx: usize) -> f32 {
        match self {
            Self::View(view) => {
                let w = view.width() as usize;
                view.pixel_alpha_f32((idx % w) as u32, (idx / w) as u32)
            }
            Self::U8(s) => s[idx] as f32 / 255.0,
            Self::F32(s) => {
                let v = s[idx];
                if v.is_finite() {
                    v.clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
        }
    }

    #[inline]
    fn exceeds(self, idx: usize, threshold: u8) -> bool {
        match self {
            Self::View(view) => {
                let w = view.width() as usize;
                view.alpha_exceeds_threshold((idx % w) as u32, (idx / w) as u32, threshold)
            }
            Self::U8(s) => s[idx] > threshold,
            Self::F32(s) => {
                let v = s[idx];
                v.is_finite() && v > threshold as f32 / 255.0
            }
        }
    }
}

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
    /// Store color independently of alpha (the default).
    #[default]
    Straight,
    /// Multiply eligible color components by alpha before storage.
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
    /// Starts with default settings and requests `levels` including the base.
    /// Zero selects one level. Validation rejects more than 16 or an overlong page chain.
    pub fn mipmapped(levels: u32) -> Self {
        Self {
            mip_levels: levels.max(1),
            ..Self::default()
        }
    }

    /// Enables or disables color propagation into low-alpha texels.
    pub const fn with_alpha_bleed(mut self, enabled: bool) -> Self {
        self.alpha_bleed = enabled;
        self
    }

    /// Sets the exclusive opacity cutoff on a 0–255 scale. `None` follows trimming.
    pub const fn with_bleed_threshold(mut self, threshold: Option<u8>) -> Self {
        self.bleed_threshold = threshold;
        self
    }

    /// Uses primary alpha for secondary dilation and mip weights when enabled.
    pub const fn with_mask_secondary_channels(mut self, enabled: bool) -> Self {
        self.mask_secondary_channels = enabled;
        self
    }

    /// Selects the output alpha convention for eligible color channels.
    pub const fn with_alpha_mode(mut self, mode: AlphaMode) -> Self {
        self.alpha_mode = mode;
        self
    }

    /// Sets the positive block alignment in pixels for both axes.
    pub const fn with_block_align(mut self, align: u32) -> Self {
        self.block_align = align;
        self
    }

    /// Selects how extruded edge and corner texels are filled.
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
}

impl BleedScratch {
    /// Creates empty scratch storage that grows on first use.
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
    }
}

/// Propagates RGB from opaque pixels into adjacent `alpha <= threshold` pixels using
/// multi-ring BFS dilation in linear light space (for `ColorSpace::Srgb` buffers) so
/// transparent pixels retain their original alpha while carrying halo-free boundary colors.
/// Supports `Rgba8`, `Bgra8`, `Rgba16` and `Rgba16F`. Other formats are unchanged.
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
    if !buf.format().has_alpha() {
        return;
    }
    let semantic = if buf.color_space() == ColorSpace::Srgb {
        ChannelSemantic::ColorSrgb
    } else {
        ChannelSemantic::LinearData
    };
    dilate(buf, semantic, None, threshold, scratch);
}

/// Performs silhouette-masked dilation on integer or floating-point surfaces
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
    dilate_masked_channel_ref(
        buf,
        semantic,
        AlphaMaskRef::U8(alpha_mask),
        threshold,
        scratch,
    );
}

pub(crate) fn dilate_masked_channel_ref(
    buf: &mut PixelBuffer,
    semantic: ChannelSemantic,
    alpha_mask: AlphaMaskRef<'_>,
    threshold: u8,
    scratch: &mut BleedScratch,
) {
    dilate(buf, semantic, Some(alpha_mask), threshold, scratch);
}

struct Neighbors<'a> {
    idx: usize,
    w: usize,
    h: usize,
    filled: &'a [bool],
}

impl Neighbors<'_> {
    #[inline]
    fn visit(&self, f: impl FnMut(usize)) {
        visit_filled_neighbors(
            self.idx % self.w,
            self.idx / self.w,
            self.w,
            self.h,
            self.filled,
            f,
        );
    }
}

trait DilationKernel {
    /// Returns false when no valid neighbor contributed (e.g. non-finite normals).
    fn apply(
        bytes: &mut [u8],
        fmt: PixelFormat,
        semantic: ChannelSemantic,
        preserve_alpha: bool,
        neighbors: Neighbors<'_>,
    ) -> bool;
}

fn dilate(
    buf: &mut PixelBuffer,
    semantic: ChannelSemantic,
    mask: Option<AlphaMaskRef<'_>>,
    threshold: u8,
    scratch: &mut BleedScratch,
) {
    let w = buf.width() as usize;
    let h = buf.height() as usize;
    let total = w * h;
    if total <= 1 || total > u32::MAX as usize || mask.is_some_and(|m| m.len() != total) {
        return;
    }
    let fmt = buf.format();
    scratch.reset(total);
    let bytes = buf.bytes_mut();
    for (idx, filled) in scratch.filled.iter_mut().enumerate() {
        *filled = match mask {
            Some(mask) => mask.exceeds(idx, threshold),
            None if fmt.is_high_precision() => {
                let alpha = fmt.read_pixel_rgba_f32(bytes, idx)[3];
                alpha.is_finite() && alpha > threshold as f32 / 255.0
            }
            None => bytes[idx * 4 + 3] > threshold,
        };
    }
    seed_initial_frontier(w, h, scratch);
    if fmt.is_high_precision() {
        propagate::<f32>(bytes, fmt, semantic, mask.is_none(), w, h, scratch);
    } else {
        propagate::<u8>(bytes, fmt, semantic, mask.is_none(), w, h, scratch);
    }
}

fn propagate<K: DilationKernel>(
    bytes: &mut [u8],
    fmt: PixelFormat,
    semantic: ChannelSemantic,
    preserve_alpha: bool,
    w: usize,
    h: usize,
    scratch: &mut BleedScratch,
) {
    for _ in 0..MAX_BLEED_RINGS {
        if scratch.frontier.is_empty() {
            break;
        }
        // Writes are invisible to neighbors until the whole ring is marked filled.
        scratch.frontier.retain(|&idx| {
            K::apply(
                bytes,
                fmt,
                semantic,
                preserve_alpha,
                Neighbors {
                    idx: idx as usize,
                    w,
                    h,
                    filled: &scratch.filled,
                },
            )
        });
        for &idx in &scratch.frontier {
            scratch.filled[idx as usize] = true;
        }
        advance_frontier(w, h, scratch);
    }
}

impl DilationKernel for u8 {
    #[inline]
    fn apply(
        bytes: &mut [u8],
        fmt: PixelFormat,
        semantic: ChannelSemantic,
        preserve_alpha: bool,
        neighbors: Neighbors<'_>,
    ) -> bool {
        let idx = neighbors.idx;
        let dst_orig = fmt.read_pixel_rgba_u8(bytes, idx);

        let mut out = match semantic {
            ChannelSemantic::TangentNormal { .. } => {
                let (mut nx, mut ny, mut nz, mut count) = (0.0f32, 0.0f32, 0.0f32, 0u32);
                neighbors.visit(|nidx| {
                    let p = fmt.read_pixel_rgba_u8(bytes, nidx);
                    let v = decode_normal_u8_vec(p, fmt);
                    nx += v[0];
                    ny += v[1];
                    nz += v[2];
                    count += 1;
                });
                if count == 0 {
                    return false;
                }
                let len = (nx * nx + ny * ny + nz * nz).sqrt();
                let unit = if len > 1e-6 {
                    [nx / len, ny / len, nz / len]
                } else {
                    [0.0, 0.0, 1.0]
                };
                encode_normal_u8_rgba(unit, dst_orig[3])
            }
            ChannelSemantic::ColorSrgb => {
                let lut = &*SRGB_TO_LINEAR_LUT;
                let (mut sr, mut sg, mut sb, mut count) = (0.0f32, 0.0f32, 0.0f32, 0u32);
                neighbors.visit(|nidx| {
                    let p = fmt.read_pixel_rgba_u8(bytes, nidx);
                    sr += lut[p[0] as usize];
                    sg += lut[p[1] as usize];
                    sb += lut[p[2] as usize];
                    count += 1;
                });
                if count == 0 {
                    return false;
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
                let (mut sr, mut sg, mut sb, mut sa, mut count) = (0u32, 0u32, 0u32, 0u32, 0u32);
                neighbors.visit(|nidx| {
                    let p = fmt.read_pixel_rgba_u8(bytes, nidx);
                    sr += p[0] as u32;
                    sg += p[1] as u32;
                    sb += p[2] as u32;
                    sa += p[3] as u32;
                    count += 1;
                });
                let Some(avg_r) = (sr + count / 2).checked_div(count) else {
                    return false;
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

        if preserve_alpha {
            out[3] = dst_orig[3];
        }
        fmt.write_pixel_rgba_u8(bytes, idx, out);
        true
    }
}

impl DilationKernel for f32 {
    #[inline]
    fn apply(
        bytes: &mut [u8],
        fmt: PixelFormat,
        semantic: ChannelSemantic,
        preserve_alpha: bool,
        neighbors: Neighbors<'_>,
    ) -> bool {
        let idx = neighbors.idx;
        let is_srgb = semantic == ChannelSemantic::ColorSrgb && !fmt.is_float();
        let orig = fmt.read_pixel_rgba_f32(bytes, idx);
        let mut out = match semantic {
            ChannelSemantic::TangentNormal { .. } => {
                let (mut nx, mut ny, mut nz, mut count) = (0.0f32, 0.0f32, 0.0f32, 0u32);
                neighbors.visit(|nidx| {
                    let p = fmt.read_pixel_rgba_f32(bytes, nidx);
                    if !p[0].is_finite() || !p[1].is_finite() || !p[2].is_finite() {
                        return;
                    }
                    let v = decode_normal_pixel_f32(p, fmt);
                    nx += v[0];
                    ny += v[1];
                    nz += v[2];
                    count += 1;
                });
                if count == 0 {
                    return false;
                }
                let len = (nx * nx + ny * ny + nz * nz).sqrt();
                let unit = if len > 1e-6 {
                    [nx / len, ny / len, nz / len]
                } else {
                    [0.0, 0.0, 1.0]
                };
                encode_normal_pixel_f32(unit, orig[3], fmt)
            }
            ChannelSemantic::ColorSrgb | ChannelSemantic::LinearData => {
                let (mut s0, mut s1, mut s2, mut s3, mut count) =
                    (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0u32);
                neighbors.visit(|nidx| {
                    let p = fmt.read_pixel_rgba_f32(bytes, nidx);
                    if is_srgb {
                        s0 += srgb_f32_to_linear(p[0]);
                        s1 += srgb_f32_to_linear(p[1]);
                        s2 += srgb_f32_to_linear(p[2]);
                    } else {
                        s0 += p[0];
                        s1 += p[1];
                        s2 += p[2];
                    }
                    s3 += p[3];
                    count += 1;
                });
                if count == 0 {
                    return false;
                }
                let inv = 1.0 / count as f32;
                let (r, g, b) = if is_srgb {
                    (
                        linear_f32_to_srgb(s0 * inv),
                        linear_f32_to_srgb(s1 * inv),
                        linear_f32_to_srgb(s2 * inv),
                    )
                } else {
                    (s0 * inv, s1 * inv, s2 * inv)
                };
                let a_out = if matches!(semantic, ChannelSemantic::ColorSrgb) {
                    orig[3]
                } else {
                    s3 * inv
                };
                [r, g, b, a_out]
            }
        };

        if preserve_alpha {
            out[3] = orig[3];
        }
        fmt.write_pixel_rgba_f32(bytes, idx, out);
        true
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
    scratch.next_frontier.clear();
    for &idx_u32 in &scratch.frontier {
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

/// Premultiplies RGB in linear light, preserving the original alpha. Use linear
/// space for floating-point HDR samples. Non-finite alpha contributes zero light.
pub fn premultiply_rgba_f32(p: [f32; 4], color_space: ColorSpace) -> [f32; 4] {
    let a = if p[3].is_finite() {
        p[3].clamp(0.0, 1.0)
    } else {
        0.0
    };
    if a == 0.0 {
        [0.0, 0.0, 0.0, p[3]]
    } else if color_space == ColorSpace::Srgb {
        [
            linear_f32_to_srgb(srgb_f32_to_linear(p[0]) * a),
            linear_f32_to_srgb(srgb_f32_to_linear(p[1]) * a),
            linear_f32_to_srgb(srgb_f32_to_linear(p[2]) * a),
            p[3],
        ]
    } else {
        [p[0] * a, p[1] * a, p[2] * a, p[3]]
    }
}

/// Converts a straight-alpha `Rgba8`, `Bgra8`, `Rgba16`, or `Rgba16F` buffer to premultiplied alpha.
pub fn premultiply_rgba(buf: &mut PixelBuffer) {
    let fmt = buf.format();
    let srgb = !fmt.is_float() && buf.color_space() == ColorSpace::Srgb;
    if matches!(fmt, PixelFormat::Rgba16 | PixelFormat::Rgba16F) {
        let total = buf.width() as usize * buf.height() as usize;
        let space = if srgb {
            ColorSpace::Srgb
        } else {
            ColorSpace::Linear
        };
        let bytes = buf.bytes_mut();
        for idx in 0..total {
            let p = fmt.read_pixel_rgba_f32(bytes, idx);
            let out = premultiply_rgba_f32(p, space);
            fmt.write_pixel_rgba_f32(bytes, idx, out);
        }
        return;
    }
    if !matches!(fmt, PixelFormat::Rgba8 | PixelFormat::Bgra8) {
        return;
    }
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

/// Computes mip dimensions. Grid-clamped sprites round odd extents up at each
/// level, while ordinary textures round down with a minimum dimension of one.
pub const fn mip_extent_size(
    mut w: u32,
    mut h: u32,
    mut mip_level: u32,
    clamp_to_grid: bool,
) -> (u32, u32) {
    while mip_level > 0 {
        if clamp_to_grid {
            w = w.div_ceil(2);
            h = h.div_ceil(2);
        } else {
            w = if w < 2 { 1 } else { w / 2 };
            h = if h < 2 { 1 } else { h / 2 };
        }
        if w <= 1 && h <= 1 {
            break;
        }
        mip_level -= 1;
    }
    (w, h)
}

/// Projects a base-level rectangle onto a mip grid with a floor-rounded
/// origin and dimensions given by [`mip_extent_size`].
pub const fn mip_rect_bounds(rect: Rect, mip_level: u32, clamp_to_grid: bool) -> Rect {
    let (w, h) = mip_extent_size(rect.w, rect.h, mip_level, clamp_to_grid);
    Rect::new(
        rect.x.unbounded_shr(mip_level),
        rect.y.unbounded_shr(mip_level),
        w,
        h,
    )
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
///
/// The mask must contain exactly one byte per source pixel in row-major order.
/// Returns an error for an incorrectly sized mask or an output larger than `max_bytes`.
///
/// ```
/// use tex_packer_core::{AlphaMode, ChannelSemantic, PixelView};
/// use tex_packer_core::sampling::downsample_mip_masked;
///
/// // Only the first height sample lies inside the albedo silhouette.
/// let heights = PixelView::from_r8(2, 1, &[200, 0])?;
/// let mip = downsample_mip_masked(
///     heights, ChannelSemantic::LinearData, AlphaMode::Straight, &[255, 0], 1024,
/// )?;
/// assert_eq!(mip.bytes(), &[200]);
/// # Ok::<(), tex_packer_core::TexPackerError>(())
/// ```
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

/// Downsamples a floating-point silhouette alpha mask using the exact same box-integration
/// grid as [`downsample_sprite_mip_masked_ref`].
pub(crate) fn downsample_alpha_mask_f32(
    mask: &[f32],
    sw: u32,
    sh: u32,
    clamp_to_grid: bool,
) -> (Vec<f32>, u32, u32) {
    let (dst_w, dst_h) = mip_extent_size(sw, sh, 1, clamp_to_grid);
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
    let mut out = vec![0.0f32; dst_w as usize * dst_h as usize];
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
                    let m = mask[row_off + sx as usize];
                    let mv = if m.is_finite() {
                        m.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    sum += mv * w;
                    w_total += w;
                }
            }
            out[dy as usize * dst_w as usize + dx as usize] = if w_total > 0.0 {
                (sum / w_total).clamp(0.0, 1.0)
            } else {
                0.0
            };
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
    downsample_sprite_mip_masked_ref(
        src,
        semantic,
        alpha_mode,
        alpha_mask.map(AlphaMaskRef::U8),
        max_bytes,
        clamp_to_grid,
    )
}

pub(crate) fn downsample_sprite_mip_masked_ref(
    src: PixelView<'_>,
    semantic: ChannelSemantic,
    alpha_mode: AlphaMode,
    alpha_mask: Option<AlphaMaskRef<'_>>,
    max_bytes: usize,
    clamp_to_grid: bool,
) -> Result<PixelBuffer> {
    let (dst_w, dst_h) = mip_extent_size(src.width(), src.height(), 1, clamp_to_grid);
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

    if src_fmt.is_high_precision() {
        let is_float = src_fmt.is_float();
        let is_srgb = semantic == ChannelSemantic::ColorSrgb && !is_float;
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

                let out_f32 = match semantic {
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
                                let p = src.pixel_rgba_f32(sx, sy);
                                if !p[0].is_finite() || !p[1].is_finite() || !p[2].is_finite() {
                                    continue;
                                }
                                let v = decode_normal_pixel_f32(p, src_fmt);
                                nx_u += v[0] * w;
                                ny_u += v[1] * w;
                                nz_u += v[2] * w;
                                let pa = if p[3].is_finite() { p[3] } else { 1.0 };
                                sum_a += pa * w;
                                w_total += w;
                                if let Some(mask) = mask_opt {
                                    let mw = w * mask.weight(row_off + sx as usize);
                                    if mw > 0.0 {
                                        nx_m += v[0] * mw;
                                        ny_m += v[1] * mw;
                                        nz_m += v[2] * mw;
                                        w_masked += mw;
                                    }
                                }
                            }
                        }
                        let (nx, ny, nz) = if w_masked > 0.0 {
                            (nx_m / w_masked, ny_m / w_masked, nz_m / w_masked)
                        } else if w_total > 0.0 {
                            (nx_u / w_total, ny_u / w_total, nz_u / w_total)
                        } else {
                            (0.0, 0.0, 1.0)
                        };
                        let len = (nx * nx + ny * ny + nz * nz).sqrt();
                        let unit = if len > 1e-6 {
                            [nx / len, ny / len, nz / len]
                        } else {
                            [0.0, 0.0, 1.0]
                        };
                        let avg_a = if w_total > 0.0 {
                            (sum_a / w_total).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        encode_normal_pixel_f32(unit, avg_a, src_fmt)
                    }
                    ChannelSemantic::LinearData | ChannelSemantic::ColorSrgb => {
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
                                let p = src.pixel_rgba_f32(sx, sy);
                                let (c0, c1, c2) = if is_srgb {
                                    (
                                        srgb_f32_to_linear(p[0]),
                                        srgb_f32_to_linear(p[1]),
                                        srgb_f32_to_linear(p[2]),
                                    )
                                } else {
                                    (p[0], p[1], p[2])
                                };
                                sr_u += c0 * w;
                                sg_u += c1 * w;
                                sb_u += c2 * w;
                                sa_u += p[3] * w;
                                w_total += w;
                                let mw = if let Some(mask) = mask_opt {
                                    w * mask.weight(row_off + sx as usize)
                                } else if matches!(semantic, ChannelSemantic::ColorSrgb)
                                    && alpha_mode == AlphaMode::Straight
                                {
                                    let pa = if p[3].is_finite() {
                                        p[3].clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };
                                    w * pa
                                } else {
                                    0.0
                                };
                                if mw > 0.0 {
                                    sr_m += c0 * mw;
                                    sg_m += c1 * mw;
                                    sb_m += c2 * mw;
                                    sa_m += p[3] * mw;
                                    w_masked += mw;
                                }
                            }
                        }
                        let (mut r, mut g, mut b) = if w_masked > 0.0 {
                            (sr_m / w_masked, sg_m / w_masked, sb_m / w_masked)
                        } else if matches!(semantic, ChannelSemantic::ColorSrgb)
                            && mask_opt.is_none()
                            && alpha_mode == AlphaMode::Straight
                        {
                            (0.0, 0.0, 0.0)
                        } else if w_total > 0.0 {
                            (sr_u / w_total, sg_u / w_total, sb_u / w_total)
                        } else {
                            (0.0, 0.0, 0.0)
                        };
                        if is_srgb {
                            r = linear_f32_to_srgb(r);
                            g = linear_f32_to_srgb(g);
                            b = linear_f32_to_srgb(b);
                        }
                        let a = if matches!(semantic, ChannelSemantic::LinearData) && w_masked > 0.0
                        {
                            sa_m / w_masked
                        } else if w_total > 0.0 {
                            sa_u / w_total
                        } else {
                            0.0
                        };
                        if is_float {
                            // Preserve unrestricted HDR energy (`> 1.0`) for Rgba16F, including
                            // 4th data channel when LinearData (only clamp true color alpha).
                            let out_a = if matches!(semantic, ChannelSemantic::LinearData) {
                                a
                            } else {
                                a.clamp(0.0, 1.0)
                            };
                            [r, g, b, out_a]
                        } else {
                            [
                                r.clamp(0.0, 1.0),
                                g.clamp(0.0, 1.0),
                                b.clamp(0.0, 1.0),
                                a.clamp(0.0, 1.0),
                            ]
                        }
                    }
                };
                src_fmt.write_pixel_rgba_f32(dst.row_mut(dy), dx as usize, out_f32);
            }
        }
        return Ok(dst);
    }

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
                            let v = decode_normal_u8_vec(p, src_fmt);
                            nx_u += v[0] * w;
                            ny_u += v[1] * w;
                            nz_u += v[2] * w;
                            sum_a += (p[3] as f32 / 255.0) * w;
                            w_total += w;
                            if let Some(mask) = mask_opt {
                                let mw = w * mask.weight(row_off + sx as usize);
                                if mw > 0.0 {
                                    nx_m += v[0] * mw;
                                    ny_m += v[1] * mw;
                                    nz_m += v[2] * mw;
                                    w_masked += mw;
                                }
                            }
                        }
                    }
                    let (nx, ny, nz) = if w_masked > 0.0 {
                        (nx_m / w_masked, ny_m / w_masked, nz_m / w_masked)
                    } else if w_total > 0.0 {
                        (nx_u / w_total, ny_u / w_total, nz_u / w_total)
                    } else {
                        (0.0, 0.0, 1.0)
                    };
                    let len = (nx * nx + ny * ny + nz * nz).sqrt();
                    let unit = if len > 1e-6 {
                        [nx / len, ny / len, nz / len]
                    } else {
                        [0.0, 0.0, 1.0]
                    };
                    let avg_a = if w_total > 0.0 {
                        (sum_a / w_total).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    encode_normal_u8_rgba(unit, (avg_a * 255.0).round() as u8)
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
                                let mw = w * mask.weight(row_off + sx as usize);
                                sr_m += r * mw;
                                sg_m += g * mw;
                                sb_m += b * mw;
                                sa_m += a * mw;
                                w_masked += mw;
                            }
                        }
                    }
                    let (sr, sg, sb, sa, inv) = if w_masked > 0.0 {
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
                                area_w * mask.weight(row_off + sx as usize)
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
                    let (ar, ag, ab) = if w_rgb > 0.0 {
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
            dst_fmt.write_pixel_rgba_u8(dst.row_mut(dy), dx as usize, out_rgba);
        }
    }

    Ok(dst)
}

/// Exact floating-point IEC 61966-2-1 sRGB -> linear-light decode.
#[inline]
pub fn srgb_f32_to_linear(s: f32) -> f32 {
    if !s.is_finite() {
        return 0.0;
    }
    let s = s.clamp(0.0, 1.0);
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// Exact floating-point IEC 61966-2-1 linear-light -> sRGB encode.
#[inline]
pub fn linear_f32_to_srgb(l: f32) -> f32 {
    if !l.is_finite() {
        return 0.0;
    }
    let l = l.clamp(0.0, 1.0);
    if l <= 0.0031308 {
        l * 12.92
    } else {
        (1.055 * l.powf(1.0 / 2.4) - 0.055).clamp(0.0, 1.0)
    }
}

#[inline]
fn srgb_to_linear(v: u8) -> f32 {
    SRGB_TO_LINEAR_LUT[v as usize]
}

#[inline]
fn linear_to_srgb(l: f32) -> u8 {
    (linear_f32_to_srgb(l) * 255.0).round() as u8
}
