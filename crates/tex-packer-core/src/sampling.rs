use tex_packer_layout::{Extent, Spacing};

use crate::channel::ChannelSemantic;
use crate::error::{Result, TexPackerError};
use crate::pixel::{ColorSpace, PixelBuffer, PixelFormat, PixelView};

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
    /// Propagate opaque neighbor RGB into fully transparent pixels (`alpha == 0`)
    /// to prevent dark/colored fringes under bilinear or mipmap filtering.
    pub alpha_bleed: bool,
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

/// Propagates RGB from opaque pixels into adjacent `alpha <= threshold` pixels using
/// multi-ring BFS dilation so transparent pixels retain `alpha = 0` while carrying valid
/// boundary colors (eliminating bilinear/mipmap dark halos). Supports `Rgba8` and `Bgra8`.
pub fn alpha_bleed_rgba(buf: &mut PixelBuffer, threshold: u8) {
    if !matches!(buf.format(), PixelFormat::Rgba8 | PixelFormat::Bgra8) {
        return;
    }
    let w = buf.width() as usize;
    let h = buf.height() as usize;
    let total = w * h;
    if total <= 1 {
        return;
    }

    let bytes = buf.bytes_mut();
    let mut filled = vec![false; total];
    let mut frontier: Vec<usize> = Vec::new();
    let mut next_frontier: Vec<usize> = Vec::new();

    for idx in 0..total {
        if bytes[idx * 4 + 3] > threshold {
            filled[idx] = true;
        }
    }

    // Seed initial frontier: unfilled pixels directly adjacent (8-connected) to any opaque pixel.
    let mut in_queue = vec![false; total];
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if filled[idx] {
                continue;
            }
            if has_filled_neighbor(x, y, w, h, &filled) {
                frontier.push(idx);
                in_queue[idx] = true;
            }
        }
    }

    // Ring-by-ring BFS dilation (at most 16 rings is plenty for bilinear + mip kernels).
    let max_rings = 16usize;
    let mut ring_colors: Vec<(usize, [u8; 3])> = Vec::new();
    for _ in 0..max_rings {
        if frontier.is_empty() {
            break;
        }
        ring_colors.clear();
        next_frontier.clear();

        for &idx in &frontier {
            let x = idx % w;
            let y = idx / w;
            let (mut sr, mut sg, mut sb, mut count) = (0u32, 0u32, 0u32, 0u32);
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
                        let off = nidx * 4;
                        sr += bytes[off] as u32;
                        sg += bytes[off + 1] as u32;
                        sb += bytes[off + 2] as u32;
                        count += 1;
                    }
                }
            }
            if let Some(avg_r) = (sr + count / 2).checked_div(count) {
                let avg_g = (sg + count / 2) / count;
                let avg_b = (sb + count / 2) / count;
                ring_colors.push((idx, [avg_r as u8, avg_g as u8, avg_b as u8]));
            }
        }

        for &(idx, rgb) in &ring_colors {
            let off = idx * 4;
            bytes[off] = rgb[0];
            bytes[off + 1] = rgb[1];
            bytes[off + 2] = rgb[2];
            // Preserve original transparent alpha!
            filled[idx] = true;
        }

        for &(idx, _) in &ring_colors {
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
                    if !filled[nidx] && !in_queue[nidx] {
                        in_queue[nidx] = true;
                        next_frontier.push(nidx);
                    }
                }
            }
        }
        core::mem::swap(&mut frontier, &mut next_frontier);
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
    downsample_sprite_mip(src, semantic, alpha_mode, max_bytes, false)
}

// A clamped sub-image occupies a fractional footprint on the page. Keep its
// last partial 2x2 cell and normalize the contributing samples in that cell.
// Standalone images retain the original floor-size, full-area resampling.
pub(crate) fn downsample_sprite_mip(
    src: PixelView<'_>,
    semantic: ChannelSemantic,
    alpha_mode: AlphaMode,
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
                    let (mut nx, mut ny, mut nz, mut sum_a, mut w_total) =
                        (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    for sy in sy_start..sy_end {
                        let wy = ((sy + 1) as f32).min(y1) - (sy as f32).max(y0);
                        if wy <= 0.0 {
                            continue;
                        }
                        for sx in sx_start..sx_end {
                            let wx = ((sx + 1) as f32).min(x1) - (sx as f32).max(x0);
                            let w = wx * wy;
                            if w <= 0.0 {
                                continue;
                            }
                            let p = src.pixel_rgba(sx, sy);
                            let vx = p[0] as f32 / 127.5 - 1.0;
                            let vy = p[1] as f32 / 127.5 - 1.0;
                            // For RG8 normal maps, reconstruct positive-hemisphere Z instead of reading B=0 as -1!
                            let vz = if src_fmt == PixelFormat::Rg8 {
                                (1.0 - vx * vx - vy * vy).max(0.0).sqrt()
                            } else {
                                p[2] as f32 / 127.5 - 1.0
                            };
                            nx += vx * w;
                            ny += vy * w;
                            nz += vz * w;
                            sum_a += (p[3] as f32 / 255.0) * w;
                            w_total += w;
                        }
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
                    let avg_a = if w_total > 0.0 {
                        (sum_a / w_total).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    [
                        ((nx * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8,
                        ((ny * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8,
                        ((nz * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8,
                        (avg_a * 255.0).round() as u8,
                    ]
                }
                ChannelSemantic::LinearData => {
                    // Independent uniform area averaging across ALL channels (never alpha-weight ORM/data!).
                    let (mut sr, mut sg, mut sb, mut sa, mut w_total) =
                        (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    for sy in sy_start..sy_end {
                        let wy = ((sy + 1) as f32).min(y1) - (sy as f32).max(y0);
                        if wy <= 0.0 {
                            continue;
                        }
                        for sx in sx_start..sx_end {
                            let wx = ((sx + 1) as f32).min(x1) - (sx as f32).max(x0);
                            let w = wx * wy;
                            if w <= 0.0 {
                                continue;
                            }
                            let p = src.pixel_rgba(sx, sy);
                            sr += (p[0] as f32 / 255.0) * w;
                            sg += (p[1] as f32 / 255.0) * w;
                            sb += (p[2] as f32 / 255.0) * w;
                            sa += (p[3] as f32 / 255.0) * w;
                            w_total += w;
                        }
                    }
                    let inv = if w_total > 0.0 { 1.0 / w_total } else { 0.0 };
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
                    for sy in sy_start..sy_end {
                        let wy = ((sy + 1) as f32).min(y1) - (sy as f32).max(y0);
                        if wy <= 0.0 {
                            continue;
                        }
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

                            let rgb_w = match alpha_mode {
                                AlphaMode::Straight => area_w * a,
                                AlphaMode::Premultiplied => area_w,
                            };
                            sr += srgb_to_linear(p[0]) * rgb_w;
                            sg += srgb_to_linear(p[1]) * rgb_w;
                            sb += srgb_to_linear(p[2]) * rgb_w;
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
fn srgb_to_linear(v: u8) -> f32 {
    let s = v as f32 / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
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
