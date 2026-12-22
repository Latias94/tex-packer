use tex_packer_layout::{Orientation, Rect};

use crate::channel::NormalRotation;
use crate::error::{Result, TexPackerError};
use crate::pixel::{PixelBuffer, PixelFormat, PixelView};
use crate::sampling::GutterMode;

/// Parameters controlling one validated blit into a target [`PixelBuffer`].
#[derive(Debug, Clone, Copy)]
pub struct BlitParams {
    pub src_rect: Rect,
    pub dst_x: u32,
    pub dst_y: u32,
    pub orientation: Orientation,
    pub extrude: u32,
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

    // Generic format conversion path.
    for row in 0..sr.h {
        let sy = sr.y + row;
        let dstart = (dy + row) as usize * dst_stride;
        let drow = &mut dst_bytes[dstart..dstart + dst_stride];
        for col in 0..sr.w {
            let mut rgba = src.pixel_rgba(sr.x + col, sy);
            if expand_rg8_normal {
                rgba[2] = reconstruct_normal_z_u8(rgba[0], rgba[1]);
            }
            write_dst_pixel(drow, (dx + col) as usize, dst_fmt, rgba);
        }
    }
}

/// Symmetric reflection around flat normal center `128`:
/// `128 -> 128`, `129 <-> 127`, `255 <-> 1`, `0 -> 255`.
#[inline]
pub const fn negate_normal_u8(v: u8) -> u8 {
    let inv = 256u16 - v as u16;
    if inv > 255 { 255 } else { inv as u8 }
}

/// Applies the configured 90° CW tangent-space normal swizzle to `[nx, ny, nz, a]`.
#[inline]
pub const fn swizzle_normal_90cw(mut rgba: [u8; 4], mode: NormalRotation) -> [u8; 4] {
    let nx = rgba[0];
    let ny = rgba[1];
    match mode {
        NormalRotation::SwizzleDirectX => {
            // DirectX / WebGPU (+Y down): (nx, ny) -> (-ny, +nx)
            rgba[0] = negate_normal_u8(ny);
            rgba[1] = nx;
        }
        NormalRotation::SwizzleOpenGl => {
            // OpenGL (+Y up): (nx, ny) -> (+ny, -nx)
            rgba[0] = ny;
            rgba[1] = negate_normal_u8(nx);
        }
        NormalRotation::Disallow | NormalRotation::Preserve => {}
    }
    rgba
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
                for xx in tx..x_end {
                    let iy = sr.y + (sr.h - 1 - xx);
                    let mut rgba = src.pixel_rgba(ix, iy);
                    if let Some(mode) = normal_rotation {
                        if src.format() == PixelFormat::Rg8 && dst_fmt != PixelFormat::Rg8 {
                            rgba[2] = reconstruct_normal_z_u8(rgba[0], rgba[1]);
                        }
                        rgba = swizzle_normal_90cw(rgba, mode);
                    }
                    write_dst_pixel(drow, (dx + xx) as usize, dst_fmt, rgba);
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

#[inline]
fn write_dst_pixel(row: &mut [u8], x: usize, format: PixelFormat, rgba: [u8; 4]) {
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
