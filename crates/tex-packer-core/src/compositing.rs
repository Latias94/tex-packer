//! Copy cropped pixels into atlas pages with orientation, normal-map conversion
//! and optional edge extrusion. [`blit`] checks bounds before writing any pixels.

use tex_packer_layout::{Orientation, Rect};

use crate::channel::NormalRotation;
use crate::error::{Result, TexPackerError};
use crate::pixel::{PixelBuffer, PixelFormat, PixelView};
use crate::sampling::GutterMode;

/// Parameters controlling one validated blit into a target [`PixelBuffer`].
#[derive(Debug, Clone, Copy)]
pub struct BlitParams {
    /// Half-open crop in unrotated source pixels.
    pub src_rect: Rect,
    /// Left edge of the destination content in page pixels, excluding the gutter.
    pub dst_x: u32,
    /// Top edge of the destination content in page pixels, excluding the gutter.
    pub dst_y: u32,
    /// Rotation applied when copying the crop to the destination.
    pub orientation: Orientation,
    /// Gutter width in destination pixels on each side of the content.
    pub extrude: u32,
    /// How to populate the extrusion gutter.
    pub gutter_mode: GutterMode,
    /// Optional tangent-space normal rotation handling when `orientation == Rotated90Cw`.
    /// `None`, `Disallow`, or `Preserve` copy pixel values unchanged; `SwizzleDirectX` maps
    /// `(nx, ny) -> (-ny, +nx)` and `SwizzleOpenGl` maps `(nx, ny) -> (+ny, -nx)` around `128`.
    pub normal_rotation: Option<NormalRotation>,
}

/// Validates all source, destination, and extrusion bounds upfront, then performs a fast
/// slice-level blit (row `copy_from_slice` when upright, 16×16 cache-tiled transpose when
/// rotated 90° CW) followed by edge/corner extrusion.
pub fn blit(src: PixelView<'_>, dst: &mut PixelBuffer, params: BlitParams) -> Result<()> {
    let sr = params.src_rect;
    if sr.is_empty() {
        return Err(TexPackerError::InvalidPixelBuffer {
            reason: "source blit rect is empty".into(),
        });
    }
    if sr.end_x() > src.width() as u64 || sr.end_y() > src.height() as u64 {
        return Err(TexPackerError::InvalidPixelBuffer {
            reason: format!(
                "source rect {:?} escapes source dimensions {}x{}",
                sr,
                src.width(),
                src.height()
            ),
        });
    }

    let (rw, rh) = match params.orientation {
        Orientation::Upright => (sr.w, sr.h),
        Orientation::Rotated90Cw => (sr.h, sr.w),
    };

    let extrude = match params.gutter_mode {
        GutterMode::Transparent => 0,
        GutterMode::ClampEdge | GutterMode::Mirror => params.extrude,
    };

    if params.dst_x < extrude || params.dst_y < extrude {
        return Err(TexPackerError::InvalidPixelBuffer {
            reason: "destination extrusion crosses top/left canvas boundary".into(),
        });
    }
    if params.dst_x as u64 + rw as u64 + extrude as u64 > dst.width() as u64
        || params.dst_y as u64 + rh as u64 + extrude as u64 > dst.height() as u64
    {
        return Err(TexPackerError::InvalidPixelBuffer {
            reason: format!(
                "destination rect ({},{},{}x{}) + extrude {extrude} escapes canvas {}x{}",
                params.dst_x,
                params.dst_y,
                rw,
                rh,
                dst.width(),
                dst.height()
            ),
        });
    }

    match params.orientation {
        Orientation::Upright => blit_upright(
            src,
            dst,
            sr,
            params.dst_x,
            params.dst_y,
            params.normal_rotation.is_some(),
        ),
        Orientation::Rotated90Cw => blit_rotated_90cw_tiled(
            src,
            dst,
            sr,
            params.dst_x,
            params.dst_y,
            params.normal_rotation,
        ),
    }

    if extrude > 0 {
        apply_extrusion(
            dst,
            params.dst_x,
            params.dst_y,
            rw,
            rh,
            extrude,
            params.gutter_mode,
        );
    }

    Ok(())
}

/// Reconstructs positive-hemisphere tangent-space Z from 128-centered RG8 `(nx, ny)`.
#[inline]
pub(crate) fn reconstruct_normal_z_u8(nx: u8, ny: u8) -> u8 {
    let vx = ((nx as f32 - 128.0) / 127.0).clamp(-1.0, 1.0);
    let vy = ((ny as f32 - 128.0) / 127.0).clamp(-1.0, 1.0);
    let vz = (1.0 - vx * vx - vy * vy).max(0.0).sqrt();
    (vz * 127.0 + 128.0).round().clamp(0.0, 255.0) as u8
}

/// Fast row-oriented upright copy (direct `copy_from_slice` when formats match).
fn blit_upright(
    src: PixelView<'_>,
    dst: &mut PixelBuffer,
    sr: Rect,
    dx: u32,
    dy: u32,
    is_tangent_normal: bool,
) {
    let src_fmt = src.format();
    let dst_fmt = dst.format();
    let dst_bpp = dst_fmt.bytes_per_pixel();
    let dst_stride = dst.stride();
    let dst_bytes = dst.bytes_mut();
    let row_pixels = sr.w as usize;

    if src_fmt == dst_fmt {
        let copy_len = row_pixels * dst_bpp;
        let sx_off = sr.x as usize * dst_bpp;
        let dx_off = dx as usize * dst_bpp;
        for row in 0..sr.h {
            let srow = src.row(sr.y + row);
            let dstart = (dy + row) as usize * dst_stride + dx_off;
            dst_bytes[dstart..dstart + copy_len].copy_from_slice(&srow[sx_off..sx_off + copy_len]);
        }
        return;
    }

    // Fast path for the most common conversion: Rgb8 -> Rgba8 (e.g. JPEG -> RGBA atlas).
    if src_fmt == PixelFormat::Rgb8 && dst_fmt == PixelFormat::Rgba8 {
        let sx_off = sr.x as usize * 3;
        let dx_off = dx as usize * 4;
        for row in 0..sr.h {
            let srow = &src.row(sr.y + row)[sx_off..sx_off + row_pixels * 3];
            let dstart = (dy + row) as usize * dst_stride + dx_off;
            let drow = &mut dst_bytes[dstart..dstart + row_pixels * 4];
            for (sp, dp) in srow
                .as_chunks::<3>()
                .0
                .iter()
                .zip(drow.as_chunks_mut::<4>().0.iter_mut())
            {
                dp[0] = sp[0];
                dp[1] = sp[1];
                dp[2] = sp[2];
                dp[3] = 255;
            }
        }
        return;
    }

    let expand_rg8_normal =
        is_tangent_normal && src_fmt == PixelFormat::Rg8 && dst_fmt != PixelFormat::Rg8;

    if src_fmt.is_high_precision() || dst_fmt.is_high_precision() {
        for row in 0..sr.h {
            let sy = sr.y + row;
            let dstart = (dy + row) as usize * dst_stride;
            let drow = &mut dst_bytes[dstart..dstart + dst_stride];
            for col in 0..sr.w {
                let mut rgba = src.pixel_rgba_f32(sr.x + col, sy);
                if is_tangent_normal && (src_fmt != dst_fmt || expand_rg8_normal) {
                    let n = decode_normal_pixel_f32(rgba, src_fmt);
                    rgba = encode_normal_pixel_f32(n, rgba[3], dst_fmt);
                }
                dst_fmt.write_pixel_rgba_f32(drow, (dx + col) as usize, rgba);
            }
        }
        return;
    }

    // Generic 8-bit format conversion path.
    for row in 0..sr.h {
        let sy = sr.y + row;
        let dstart = (dy + row) as usize * dst_stride;
        let drow = &mut dst_bytes[dstart..dstart + dst_stride];
        for col in 0..sr.w {
            let mut rgba = src.pixel_rgba(sr.x + col, sy);
            if expand_rg8_normal {
                rgba[2] = reconstruct_normal_z_u8(rgba[0], rgba[1]);
            }
            dst_fmt.write_pixel_rgba_u8(drow, (dx + col) as usize, rgba);
        }
    }
}

/// Decodes one 128-centered 8-bit tangent normal axis into `[-1.0, 1.0]`.
#[inline]
pub(crate) fn decode_normal_u8(v: u8) -> f32 {
    ((v as f32 - 128.0) / 127.0).clamp(-1.0, 1.0)
}

/// Encodes one signed `[-1.0, 1.0]` tangent normal axis into 128-centered `u8`.
#[inline]
pub(crate) fn encode_normal_u8(v: f32) -> u8 {
    (v.clamp(-1.0, 1.0) * 127.0 + 128.0)
        .round()
        .clamp(0.0, 255.0) as u8
}

/// Decodes an 8-bit RGBA tangent-normal pixel into signed `[nx, ny, nz]`,
/// automatically reconstructing positive-hemisphere `+Z` for `Rg8` inputs.
#[inline]
pub(crate) fn decode_normal_u8_vec(rgba: [u8; 4], fmt: PixelFormat) -> [f32; 3] {
    let vx = decode_normal_u8(rgba[0]);
    let vy = decode_normal_u8(rgba[1]);
    let vz = if fmt == PixelFormat::Rg8 {
        (1.0 - vx * vx - vy * vy).max(0.0).sqrt()
    } else {
        decode_normal_u8(rgba[2])
    };
    [vx, vy, vz]
}

/// Encodes signed `[nx, ny, nz]` plus `alpha` into 128-centered RGBA8.
#[inline]
pub(crate) fn encode_normal_u8_rgba(n: [f32; 3], alpha: u8) -> [u8; 4] {
    [
        encode_normal_u8(n[0]),
        encode_normal_u8(n[1]),
        encode_normal_u8(n[2]),
        alpha,
    ]
}

/// Decodes a format-specific encoded tangent normal pixel `[r, g, b, a]` (normalized `0..=1`)
/// into signed unit-space components `[-1, 1]` using exact format centers:
/// - 8-bit UNORM: center `128 / 255`, scale `127 / 255`
/// - 16-bit UNORM (`Rgba16`): center `32768 / 65535`, scale `32767 / 65535`
/// - Floating-point (`Rgba16F`): center `0.5`, scale `0.5`
///
/// Automatically reconstructs positive-hemisphere `+Z` for `Rg8` inputs.
#[inline]
pub fn decode_normal_pixel_f32(px: [f32; 4], fmt: PixelFormat) -> [f32; 3] {
    let decode_axis = |v: f32| -> f32 {
        match fmt {
            PixelFormat::Rgba16 => ((v * 65535.0 - 32768.0) / 32767.0).clamp(-1.0, 1.0),
            PixelFormat::Rgba16F => (v * 2.0 - 1.0).clamp(-1.0, 1.0),
            PixelFormat::R8
            | PixelFormat::Rg8
            | PixelFormat::Rgb8
            | PixelFormat::Rgba8
            | PixelFormat::Bgra8
            | PixelFormat::R16 => ((v * 255.0 - 128.0) / 127.0).clamp(-1.0, 1.0),
        }
    };
    let vx = decode_axis(px[0]);
    let vy = decode_axis(px[1]);
    let vz = if fmt == PixelFormat::Rg8 {
        (1.0 - vx * vx - vy * vy).max(0.0).sqrt()
    } else {
        decode_axis(px[2])
    };
    [vx, vy, vz]
}

/// Encodes signed normal vector `[nx, ny, nz]` in `[-1, 1]` plus alpha into normalized `f32`
/// ready for [`PixelFormat::write_pixel_rgba_f32`], preserving exact `128` (8-bit) and `32768` (`Rgba16`) centers.
#[inline]
pub fn encode_normal_pixel_f32(n: [f32; 3], alpha: f32, fmt: PixelFormat) -> [f32; 4] {
    let encode_axis = |c: f32| -> f32 {
        let clamped = c.clamp(-1.0, 1.0);
        match fmt {
            PixelFormat::Rgba16 => {
                let q = (clamped * 32767.0 + 32768.0).round().clamp(0.0, 65535.0);
                q / 65535.0
            }
            PixelFormat::Rgba16F => clamped * 0.5 + 0.5,
            PixelFormat::R8
            | PixelFormat::Rg8
            | PixelFormat::Rgb8
            | PixelFormat::Rgba8
            | PixelFormat::Bgra8
            | PixelFormat::R16 => {
                let q = (clamped * 127.0 + 128.0).round().clamp(0.0, 255.0);
                q / 255.0
            }
        }
    };
    [
        encode_axis(n[0]),
        encode_axis(n[1]),
        encode_axis(n[2]),
        alpha,
    ]
}

/// Direction of a 90° clockwise tangent-space normal swizzle (forward during packing, inverse during unpacking).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NormalSwizzleDirection {
    /// Packing transform applied when rotating a sprite 90° CW into an atlas page.
    Forward90Cw,
    /// Inverse transform restoring original tangent-space orientation when unpacking a rotated sprite.
    Inverse90Cw,
}

/// Symmetric reflection around flat normal center `32768` for 16-bit UNORM normals:
/// `32768 -> 32768`, `32769 <-> 32767`, `65535 <-> 1`, `0 -> 65535`.
#[inline]
pub const fn negate_normal_u16(v: u16) -> u16 {
    let inv = 65536u32 - v as u32;
    if inv > 65535 { 65535 } else { inv as u16 }
}

/// Symmetric reflection around flat normal center `128`:
/// `128 -> 128`, `129 <-> 127`, `255 <-> 1`, `0 -> 255`.
#[inline]
pub const fn negate_normal_u8(v: u8) -> u8 {
    let inv = 256u16 - v as u16;
    if inv > 255 { 255 } else { inv as u8 }
}

/// Applies a forward or inverse 90° CW tangent-space normal swizzle to signed `[-1, 1]` `[nx, ny, nz]`.
#[inline]
pub fn swizzle_normal_vec(
    mut n: [f32; 3],
    mode: NormalRotation,
    dir: NormalSwizzleDirection,
) -> [f32; 3] {
    let (nx, ny) = (n[0], n[1]);
    match (mode, dir) {
        (NormalRotation::SwizzleDirectX, NormalSwizzleDirection::Forward90Cw)
        | (NormalRotation::SwizzleOpenGl, NormalSwizzleDirection::Inverse90Cw) => {
            n[0] = -ny;
            n[1] = nx;
        }
        (NormalRotation::SwizzleOpenGl, NormalSwizzleDirection::Forward90Cw)
        | (NormalRotation::SwizzleDirectX, NormalSwizzleDirection::Inverse90Cw) => {
            n[0] = ny;
            n[1] = -nx;
        }
        (NormalRotation::Disallow | NormalRotation::Preserve, _) => {}
    }
    n
}

/// Applies a forward or inverse 90° CW tangent-space normal swizzle to 128-centered RGBA8 `[nx, ny, nz, a]`.
#[inline]
pub const fn swizzle_normal_u8(
    mut rgba: [u8; 4],
    mode: NormalRotation,
    dir: NormalSwizzleDirection,
) -> [u8; 4] {
    let (nx, ny) = (rgba[0], rgba[1]);
    match (mode, dir) {
        (NormalRotation::SwizzleDirectX, NormalSwizzleDirection::Forward90Cw)
        | (NormalRotation::SwizzleOpenGl, NormalSwizzleDirection::Inverse90Cw) => {
            rgba[0] = negate_normal_u8(ny);
            rgba[1] = nx;
        }
        (NormalRotation::SwizzleOpenGl, NormalSwizzleDirection::Forward90Cw)
        | (NormalRotation::SwizzleDirectX, NormalSwizzleDirection::Inverse90Cw) => {
            rgba[0] = ny;
            rgba[1] = negate_normal_u8(nx);
        }
        (NormalRotation::Disallow | NormalRotation::Preserve, _) => {}
    }
    rgba
}

/// Applies a forward or inverse 90° CW tangent-space normal swizzle to 32768-centered RGBA16 `[nx, ny, nz, a]`.
#[inline]
pub const fn swizzle_normal_u16(
    mut rgba: [u16; 4],
    mode: NormalRotation,
    dir: NormalSwizzleDirection,
) -> [u16; 4] {
    let (nx, ny) = (rgba[0], rgba[1]);
    match (mode, dir) {
        (NormalRotation::SwizzleDirectX, NormalSwizzleDirection::Forward90Cw)
        | (NormalRotation::SwizzleOpenGl, NormalSwizzleDirection::Inverse90Cw) => {
            rgba[0] = negate_normal_u16(ny);
            rgba[1] = nx;
        }
        (NormalRotation::SwizzleOpenGl, NormalSwizzleDirection::Forward90Cw)
        | (NormalRotation::SwizzleDirectX, NormalSwizzleDirection::Inverse90Cw) => {
            rgba[0] = ny;
            rgba[1] = negate_normal_u16(nx);
        }
        (NormalRotation::Disallow | NormalRotation::Preserve, _) => {}
    }
    rgba
}

/// Applies a forward or inverse 90° CW tangent-space normal swizzle to `[0.0..=1.0]` encoded `f32` `[nx, ny, nz, a]`.
#[inline]
pub const fn swizzle_normal_f32(
    mut rgba: [f32; 4],
    mode: NormalRotation,
    dir: NormalSwizzleDirection,
) -> [f32; 4] {
    let (nx, ny) = (rgba[0], rgba[1]);
    match (mode, dir) {
        (NormalRotation::SwizzleDirectX, NormalSwizzleDirection::Forward90Cw)
        | (NormalRotation::SwizzleOpenGl, NormalSwizzleDirection::Inverse90Cw) => {
            rgba[0] = 1.0 - ny;
            rgba[1] = nx;
        }
        (NormalRotation::SwizzleOpenGl, NormalSwizzleDirection::Forward90Cw)
        | (NormalRotation::SwizzleDirectX, NormalSwizzleDirection::Inverse90Cw) => {
            rgba[0] = ny;
            rgba[1] = 1.0 - nx;
        }
        (NormalRotation::Disallow | NormalRotation::Preserve, _) => {}
    }
    rgba
}

/// Applies the configured forward 90° CW tangent-space normal swizzle to `[nx, ny, nz, a]`.
#[inline]
pub const fn swizzle_normal_90cw(rgba: [u8; 4], mode: NormalRotation) -> [u8; 4] {
    swizzle_normal_u8(rgba, mode, NormalSwizzleDirection::Forward90Cw)
}

/// 16×16 cache-tiled 90° clockwise rotation blit:
/// destination `(xx, yy)` reads source `(sx + yy, sy + (sh - 1 - xx))`.
fn blit_rotated_90cw_tiled(
    src: PixelView<'_>,
    dst: &mut PixelBuffer,
    sr: Rect,
    dx: u32,
    dy: u32,
    normal_rotation: Option<NormalRotation>,
) {
    const TILE: u32 = 16;
    let rw = sr.h;
    let rh = sr.w;
    let dst_fmt = dst.format();
    let dst_stride = dst.stride();
    let dst_bytes = dst.bytes_mut();

    let high_precision = src.format().is_high_precision() || dst_fmt.is_high_precision();
    let needs_swizzle = matches!(
        normal_rotation,
        Some(NormalRotation::SwizzleDirectX | NormalRotation::SwizzleOpenGl)
    );
    let same_format_raw_copy = src.format() == dst_fmt && !needs_swizzle;
    let bpp = dst_fmt.bytes_per_pixel();

    let mut ty = 0;
    while ty < rh {
        let y_end = (ty + TILE).min(rh);
        let mut tx = 0;
        while tx < rw {
            let x_end = (tx + TILE).min(rw);
            for yy in ty..y_end {
                let ix = sr.x + yy;
                let drow_start = (dy + yy) as usize * dst_stride;
                let drow = &mut dst_bytes[drow_start..drow_start + dst_stride];
                if same_format_raw_copy {
                    // Exact bit-preserving copy for upright-compatible & NormalRotation::Preserve/Disallow.
                    for xx in tx..x_end {
                        let iy = sr.y + (sr.h - 1 - xx);
                        let srow = src.row(iy);
                        let soff = ix as usize * bpp;
                        let doff = (dx + xx) as usize * bpp;
                        drow[doff..doff + bpp].copy_from_slice(&srow[soff..soff + bpp]);
                    }
                } else if high_precision {
                    for xx in tx..x_end {
                        let iy = sr.y + (sr.h - 1 - xx);
                        let mut rgba = src.pixel_rgba_f32(ix, iy);
                        if let Some(mode) = normal_rotation {
                            let n = decode_normal_pixel_f32(rgba, src.format());
                            let rotated =
                                swizzle_normal_vec(n, mode, NormalSwizzleDirection::Forward90Cw);
                            rgba = encode_normal_pixel_f32(rotated, rgba[3], dst_fmt);
                        }
                        dst_fmt.write_pixel_rgba_f32(drow, (dx + xx) as usize, rgba);
                    }
                } else {
                    for xx in tx..x_end {
                        let iy = sr.y + (sr.h - 1 - xx);
                        let mut rgba = src.pixel_rgba(ix, iy);
                        if let Some(mode) = normal_rotation {
                            if src.format() == PixelFormat::Rg8 && dst_fmt != PixelFormat::Rg8 {
                                rgba[2] = reconstruct_normal_z_u8(rgba[0], rgba[1]);
                            }
                            rgba =
                                swizzle_normal_u8(rgba, mode, NormalSwizzleDirection::Forward90Cw);
                        }
                        dst_fmt.write_pixel_rgba_u8(drow, (dx + xx) as usize, rgba);
                    }
                }
            }
            tx += TILE;
        }
        ty += TILE;
    }
}

/// Row/column slice-based edge and corner extrusion (supports `ClampEdge` and `Mirror`).
fn apply_extrusion(
    dst: &mut PixelBuffer,
    dx: u32,
    dy: u32,
    rw: u32,
    rh: u32,
    extrude: u32,
    mode: GutterMode,
) {
    let bpp = dst.format().bytes_per_pixel();
    let stride = dst.stride();
    let bytes = dst.bytes_mut();
    let row_bytes = rw as usize * bpp;
    let dx_off = dx as usize * bpp;

    // 1. Extrude top and bottom rows using full-row slice copies.
    for e in 1..=extrude {
        let src_top_y = match mode {
            GutterMode::Mirror => dy + (e - 1).min(rh - 1),
            _ => dy,
        };
        let dst_top_y = dy - e;
        copy_within_rows(bytes, stride, src_top_y, dst_top_y, dx_off, row_bytes);

        let src_bot_y = match mode {
            GutterMode::Mirror => dy + rh - 1 - (e - 1).min(rh - 1),
            _ => dy + rh - 1,
        };
        let dst_bot_y = dy + rh - 1 + e;
        copy_within_rows(bytes, stride, src_bot_y, dst_bot_y, dx_off, row_bytes);
    }

    // 2. Extrude left and right columns across the ENTIRE vertical band [dy - extrude .. dy + rh + extrude)
    // which AUTOMATICALLY fills all 4 corners accurately in one pass!
    let band_y0 = dy - extrude;
    let band_y1 = dy + rh + extrude;
    for y in band_y0..band_y1 {
        let row_start = y as usize * stride;
        let row = &mut bytes[row_start..row_start + stride];
        for e in 1..=extrude {
            let src_lx = match mode {
                GutterMode::Mirror => dx + (e - 1).min(rw - 1),
                _ => dx,
            };
            let dst_lx = dx - e;
            let s = src_lx as usize * bpp;
            let d = dst_lx as usize * bpp;
            row.copy_within(s..s + bpp, d);

            let src_rx = match mode {
                GutterMode::Mirror => dx + rw - 1 - (e - 1).min(rw - 1),
                _ => dx + rw - 1,
            };
            let dst_rx = dx + rw - 1 + e;
            let s = src_rx as usize * bpp;
            let d = dst_rx as usize * bpp;
            row.copy_within(s..s + bpp, d);
        }
    }
}

#[inline]
fn copy_within_rows(
    bytes: &mut [u8],
    stride: usize,
    src_y: u32,
    dst_y: u32,
    x_off: usize,
    len: usize,
) {
    let s = src_y as usize * stride + x_off;
    let d = dst_y as usize * stride + x_off;
    bytes.copy_within(s..s + len, d);
}
