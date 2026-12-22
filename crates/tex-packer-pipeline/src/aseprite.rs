//! Pure-Rust, zero-unsafe Aseprite (`.ase` / `.aseprite`) binary reader.
//!
//! Supports the official Aseprite binary format specification:
//! - 32bpp RGBA, 16bpp Grayscale, and 8bpp Indexed color depths
//! - Header `file_size`, `flags` (valid layer/group opacity), and default `speed` (offset 18)
//! - Layer visibility, Background layer transparent-index rules, and nested group hierarchy (`0x2004`)
//! - Strict rejection of unsupported visible blend modes, isolated group opacity, or tilemap cels
//! - Raw, Linked (`Arc`-shared zero-duplicate pixels), and Zlib-compressed cels (`0x2005`) with
//!   strict per-cel and cumulative memory budgets
//! - Palette chunks (`0x2019` taking precedence over legacy `0x0004` / 6-bit `0x0011`) with
//!   per-frame palette snapshots so indexed palette animation & linked cels render accurately
//! - Frame Tags (`0x2018`) mapped directly to [`AnimationDirection`] & repeat counts
//! - Multi-keyframe Slices (`0x2022`) resolved per frame in canvas coordinates for `pivot` & 9-slice

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use flate2::read::ZlibDecoder;
use tex_packer_core::{AnimationDirection, ColorSpace, Extent, PixelBuffer, PixelFormat};

use crate::error::{PipelineError, Result};

const HEADER_MAGIC: u16 = 0xA5E0;
const FRAME_MAGIC: u16 = 0xF1FA;
const CHUNK_OLD_PALETTE_8BIT: u16 = 0x0004;
const CHUNK_OLD_PALETTE_6BIT: u16 = 0x0011;
const CHUNK_LAYER: u16 = 0x2004;
const CHUNK_CEL: u16 = 0x2005;
const CHUNK_TAGS: u16 = 0x2018;
const CHUNK_PALETTE: u16 = 0x2019;
const CHUNK_SLICE: u16 = 0x2022;

const HEADER_FLAG_LAYER_OPACITY_VALID: u32 = 1;
const HEADER_FLAG_GROUP_BLEND_OPACITY_VALID: u32 = 2;

const MAX_FRAMES: usize = 4096;

/// One composited frame extracted from an Aseprite document, with frame-resolved slice metadata.
#[derive(Debug, Clone)]
pub struct AsepriteFrame {
    /// Frame display time in milliseconds after applying the header fallback.
    pub duration_ms: u32,
    /// Visible layers composited onto a full-canvas RGBA8 image.
    pub buffer: PixelBuffer,
    /// Slice anchor normalized by canvas width and height for this frame.
    pub pivot: Option<[f32; 2]>,
    /// Fixed margins `[left, top, right, bottom]` in canvas pixels for this frame.
    pub nine_slice: Option<[u32; 4]>,
}

/// One animation tag extracted from an Aseprite document.
#[derive(Debug, Clone)]
pub struct AsepriteTag {
    /// Tag name used to derive the animation clip name.
    pub name: String,
    /// Zero-based index of the first frame, inclusive.
    pub from_frame: usize,
    /// Zero-based index of the last frame, inclusive.
    pub to_frame: usize,
    /// Playback order within the tagged range.
    pub direction: AnimationDirection,
    /// Explicit repeat count, or `None` for an Aseprite repeat field of zero.
    pub repeat: Option<u32>,
}

/// Decoded Aseprite document with composited RGBA8 frames, tags, and document-level first slice fallback.
#[derive(Debug, Clone)]
pub struct AsepriteDocument {
    /// Canvas width in pixels shared by all frames.
    pub width: u32,
    /// Canvas height in pixels shared by all frames.
    pub height: u32,
    /// Composited frames in timeline order.
    pub frames: Vec<AsepriteFrame>,
    /// Named playback ranges referring to indices in [`Self::frames`].
    pub tags: Vec<AsepriteTag>,
    /// Normalized pivot resolved for the first frame.
    pub pivot: Option<[f32; 2]>,
    /// Nine-slice insets resolved for the first frame.
    pub nine_slice: Option<[u32; 4]>,
}

#[derive(Debug, Clone)]
struct LayerInfo {
    layer_type: u16,
    blend_mode: u16,
    opacity: u8,
    child_level: u16,
    is_background: bool,
    effective_visible: bool,
    has_unsupported_group_effect: bool,
}

#[derive(Debug, Clone)]
struct RawCel {
    layer_index: usize,
    x: i16,
    y: i16,
    opacity: u8,
    z_index: i16,
    width: u16,
    height: u16,
    /// Shared raw pixel bytes in native document color depth (`1`/`2`/`4` bytes per pixel)
    /// so linked cels share memory with zero cloning and evaluate against the target frame's palette.
    raw_pixels: Arc<[u8]>,
}

#[derive(Debug, Clone)]
struct SliceKey {
    frame_num: u32,
    pivot: Option<[f32; 2]>,
    nine_slice: Option<[u32; 4]>,
}

#[derive(Debug, Clone)]
struct SliceTrack {
    keys: Vec<SliceKey>,
}

struct FrameData {
    duration_ms: u32,
    cels: Vec<RawCel>,
    palette: [[u8; 4]; 256],
}

/// Parses an Aseprite `.ase`/`.aseprite` file from raw bytes, enforcing strict structural bounds
/// and `max_buffer_bytes` memory budgets before allocating frame or cel buffers.
///
/// `path` supplies context for diagnostics. Malformed chunks, unsupported
/// visible layer features, and buffer budget violations fail the parse.
pub fn parse_aseprite(
    raw: &[u8],
    path: &Path,
    max_buffer_bytes: usize,
) -> Result<AsepriteDocument> {
    let err = |msg: String| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: format!("aseprite: {msg}"),
    };

    if raw.len() < 128 {
        return Err(err("file shorter than 128-byte header".into()));
    }
    let declared_size = read_u32(raw, 0) as usize;
    if declared_size != raw.len() {
        return Err(err(format!(
            "header file_size {declared_size} does not match actual length {}",
            raw.len()
        )));
    }
    let magic = read_u16(raw, 4);
    if magic != HEADER_MAGIC {
        return Err(err(format!("invalid header magic 0x{magic:04X}")));
    }
    let frame_count = read_u16(raw, 6) as usize;
    let width = read_u16(raw, 8) as u32;
    let height = read_u16(raw, 10) as u32;
    let color_depth = read_u16(raw, 12);
    let header_flags = read_u32(raw, 14);
    let default_speed = read_u16(raw, 18) as u32;
    let transparent_index = raw[28];

    let layer_opacity_valid = (header_flags & HEADER_FLAG_LAYER_OPACITY_VALID) != 0;
    let group_blend_opacity_valid = (header_flags & HEADER_FLAG_GROUP_BLEND_OPACITY_VALID) != 0;

    if frame_count == 0 || frame_count > MAX_FRAMES {
        return Err(err(format!(
            "frame count {frame_count} out of valid range 1..={MAX_FRAMES}"
        )));
    }
    if width == 0 || height == 0 {
        return Err(err("canvas width/height must be positive".into()));
    }
    if !matches!(color_depth, 8 | 16 | 32) {
        return Err(err(format!("unsupported color depth {color_depth} bpp")));
    }

    let frame_bytes = (width as u128) * (height as u128) * 4;
    if frame_bytes > max_buffer_bytes as u128 {
        return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
            requested: frame_bytes,
            limit: max_buffer_bytes,
        }
        .into());
    }
    let doc_budget = (max_buffer_bytes as u128).saturating_mul(4);
    let total_frame_est = frame_bytes.saturating_mul(frame_count as u128);
    if total_frame_est > doc_budget {
        return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
            requested: total_frame_est,
            limit: max_buffer_bytes,
        }
        .into());
    }

    // Raw palette colors without clobbering `transparent_index` (Background layers use its RGB!).
    let mut palette = [[0u8, 0, 0, 255]; 256];
    let mut seen_new_palette = false;

    let mut layers: Vec<LayerInfo> = Vec::new();
    let mut tags: Vec<AsepriteTag> = Vec::new();
    let mut slices: Vec<SliceTrack> = Vec::new();
    let mut frame_records: Vec<FrameData> = Vec::with_capacity(frame_count);
    let mut cumulative_cel_bytes: u128 = 0;
    let mut cursor = 128usize;

    for frame_idx in 0..frame_count {
        if cursor + 16 > raw.len() {
            return Err(err(format!("truncated frame {frame_idx} header")));
        }
        let frame_size = read_u32(raw, cursor) as usize;
        let f_magic = read_u16(raw, cursor + 4);
        if f_magic != FRAME_MAGIC {
            return Err(err(format!(
                "frame {frame_idx} invalid magic 0x{f_magic:04X}"
            )));
        }
        let old_chunks = read_u16(raw, cursor + 6) as u32;
        let duration_raw = read_u16(raw, cursor + 8) as u32;
        let new_chunks = read_u32(raw, cursor + 12);
        let chunk_count = if new_chunks == 0 {
            old_chunks
        } else {
            new_chunks
        };
        let duration_ms = if duration_raw == 0 {
            default_speed.max(1)
        } else {
            duration_raw
        };

        if frame_size < 16 || cursor.checked_add(frame_size).is_none_or(|e| e > raw.len()) {
            return Err(err(format!(
                "frame {frame_idx} size {frame_size} out of bounds"
            )));
        }
        let frame_end = cursor + frame_size;
        let mut cpos = cursor + 16;
        let mut cels_this_frame: Vec<RawCel> = Vec::new();

        for _ in 0..chunk_count {
            if cpos + 6 > frame_end {
                return Err(err(format!("frame {frame_idx} truncated chunk header")));
            }
            let chunk_size = read_u32(raw, cpos) as usize;
            let chunk_type = read_u16(raw, cpos + 4);
            if chunk_size < 6 || cpos.checked_add(chunk_size).is_none_or(|e| e > frame_end) {
                return Err(err(format!(
                    "frame {frame_idx} chunk 0x{chunk_type:04X} size {chunk_size} out of bounds"
                )));
            }
            let data = &raw[cpos + 6..cpos + chunk_size];

            match chunk_type {
                CHUNK_OLD_PALETTE_8BIT => {
                    if !seen_new_palette {
                        parse_old_palette(data, &mut palette, false, frame_idx, path)?;
                    }
                }
                CHUNK_OLD_PALETTE_6BIT => {
                    if !seen_new_palette {
                        parse_old_palette(data, &mut palette, true, frame_idx, path)?;
                    }
                }
                CHUNK_PALETTE => {
                    seen_new_palette = true;
                    parse_palette(data, &mut palette, frame_idx, path)?;
                }
                CHUNK_LAYER => {
                    let layer = parse_layer(
                        data,
                        &layers,
                        layer_opacity_valid,
                        group_blend_opacity_valid,
                        frame_idx,
                        path,
                    )?;
                    layers.push(layer);
                }
                CHUNK_CEL => {
                    if let Some(cel) = parse_cel(
                        data,
                        color_depth,
                        &layers,
                        &frame_records,
                        frame_idx,
                        max_buffer_bytes,
                        doc_budget,
                        &mut cumulative_cel_bytes,
                        path,
                    )? {
                        cels_this_frame.push(cel);
                    }
                }
                CHUNK_TAGS => parse_tags(data, frame_count, &mut tags, frame_idx, path)?,
                CHUNK_SLICE => {
                    let track = parse_slice(data, width, height, frame_idx, path)?;
                    slices.push(track);
                }
                _ => {}
            }

            cpos += chunk_size;
        }

        frame_records.push(FrameData {
            duration_ms,
            cels: cels_this_frame,
            palette,
        });
        cursor = frame_end;
    }

    // Validate visible layer semantics before compositing.
    for (l_idx, layer) in layers.iter().enumerate() {
        if !layer.effective_visible {
            continue;
        }
        if layer.layer_type == 0 && layer.blend_mode != 0 {
            return Err(err(format!(
                "visible layer {l_idx} uses unsupported blend mode {} (only Normal blend mode 0 is supported)",
                layer.blend_mode
            )));
        }
        if layer.layer_type == 0 && layer.has_unsupported_group_effect {
            return Err(err(format!(
                "visible layer {l_idx} belongs to a layer group with non-normal blend mode or opacity < 255 (isolated group compositing is unsupported)"
            )));
        }
    }

    // Composite visible cels into each frame's RGBA8 PixelBuffer using that frame's final palette.
    let extent = Extent::new(width, height)?;
    let mut frames = Vec::with_capacity(frame_count);
    for (frame_idx, mut rec) in frame_records.into_iter().enumerate() {
        let mut canvas = PixelBuffer::new_zeroed(
            extent,
            PixelFormat::Rgba8,
            ColorSpace::Srgb,
            max_buffer_bytes,
        )?;
        // Aseprite draw order: `(layer_index + z_index)` ascending, tie-break by `z_index` then `layer_index`.
        rec.cels.sort_by_key(|c| {
            (
                c.layer_index as i32 + c.z_index as i32,
                c.z_index as i32,
                c.layer_index,
            )
        });
        for cel in &rec.cels {
            let Some(layer) = layers.get(cel.layer_index) else {
                return Err(err(format!(
                    "frame {frame_idx} cel references out-of-range layer {}",
                    cel.layer_index
                )));
            };
            if !layer.effective_visible
                || layer.layer_type != 0
                || cel.opacity == 0
                || layer.opacity == 0
            {
                continue;
            }
            let combined_opacity = ((cel.opacity as u16 * layer.opacity as u16 + 127) / 255) as u8;
            composite_cel_over(
                &mut canvas,
                cel,
                color_depth,
                &rec.palette,
                transparent_index,
                layer.is_background,
                combined_opacity,
            );
        }
        let (frame_pivot, frame_nine_slice) = resolve_slices_for_frame(&slices, frame_idx as u32);
        frames.push(AsepriteFrame {
            duration_ms: rec.duration_ms,
            buffer: canvas,
            pivot: frame_pivot,
            nine_slice: frame_nine_slice,
        });
    }

    let doc_pivot = frames.first().and_then(|f| f.pivot);
    let doc_nine_slice = frames.first().and_then(|f| f.nine_slice);

    Ok(AsepriteDocument {
        width,
        height,
        frames,
        tags,
        pivot: doc_pivot,
        nine_slice: doc_nine_slice,
    })
}

fn resolve_slices_for_frame(
    slices: &[SliceTrack],
    frame_idx: u32,
) -> (Option<[f32; 2]>, Option<[u32; 4]>) {
    let mut pivot = None;
    let mut nine_slice = None;
    for track in slices {
        // Active slice key at `frame_idx` is the last keyframe with `key.frame_num <= frame_idx`.
        let active = track
            .keys
            .iter()
            .filter(|k| k.frame_num <= frame_idx)
            .max_by_key(|k| k.frame_num);
        if let Some(k) = active {
            if pivot.is_none() && k.pivot.is_some() {
                pivot = k.pivot;
            }
            if nine_slice.is_none() && k.nine_slice.is_some() {
                nine_slice = k.nine_slice;
            }
        }
    }
    (pivot, nine_slice)
}

fn parse_old_palette(
    data: &[u8],
    palette: &mut [[u8; 4]; 256],
    six_bit: bool,
    frame_idx: usize,
    path: &Path,
) -> Result<()> {
    let err = |msg: String| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: format!("aseprite frame {frame_idx} old palette: {msg}"),
    };
    if data.len() < 2 {
        return Err(err("truncated packet count".into()));
    }
    let packets = read_u16(data, 0) as usize;
    let mut pos = 2usize;
    let mut color_idx = 0usize;
    for _ in 0..packets {
        if pos + 2 > data.len() {
            return Err(err("truncated palette packet header".into()));
        }
        color_idx += data[pos] as usize;
        let count = if data[pos + 1] == 0 {
            256usize
        } else {
            data[pos + 1] as usize
        };
        pos += 2;
        for _ in 0..count {
            if pos + 3 > data.len() {
                return Err(err("truncated palette RGB entry".into()));
            }
            if color_idx >= 256 {
                return Err(err("palette index exceeds 255".into()));
            }
            let scale = |v: u8| -> u8 {
                if six_bit {
                    ((v.min(63) as u16 * 255 + 31) / 63) as u8
                } else {
                    v
                }
            };
            palette[color_idx] = [
                scale(data[pos]),
                scale(data[pos + 1]),
                scale(data[pos + 2]),
                255,
            ];
            pos += 3;
            color_idx += 1;
        }
    }
    Ok(())
}

fn parse_palette(
    data: &[u8],
    palette: &mut [[u8; 4]; 256],
    frame_idx: usize,
    path: &Path,
) -> Result<()> {
    let err = |msg: String| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: format!("aseprite frame {frame_idx} palette 0x2019: {msg}"),
    };
    if data.len() < 20 {
        return Err(err("chunk shorter than 20-byte header".into()));
    }
    let first = read_u32(data, 4) as usize;
    let last = read_u32(data, 8) as usize;
    if first > last {
        return Err(err(format!("invalid range {first}..={last}")));
    }
    let mut pos = 20usize;
    for idx in first..=last {
        if pos + 6 > data.len() {
            return Err(err(format!("truncated palette entry {idx}")));
        }
        let flags = read_u16(data, pos);
        let r = data[pos + 2];
        let g = data[pos + 3];
        let b = data[pos + 4];
        let a = data[pos + 5];
        pos += 6;
        if (flags & 1) != 0 {
            if pos + 2 > data.len() {
                return Err(err(format!("truncated color name length at entry {idx}")));
            }
            let name_len = read_u16(data, pos) as usize;
            if pos.checked_add(2 + name_len).is_none_or(|e| e > data.len()) {
                return Err(err(format!("truncated color name at entry {idx}")));
            }
            pos += 2 + name_len;
        }
        if let Some(slot) = palette.get_mut(idx) {
            *slot = [r, g, b, a];
        }
    }
    Ok(())
}

fn parse_layer(
    data: &[u8],
    prev_layers: &[LayerInfo],
    layer_opacity_valid: bool,
    group_blend_opacity_valid: bool,
    frame_idx: usize,
    path: &Path,
) -> Result<LayerInfo> {
    if data.len() < 18 {
        return Err(PipelineError::Decode {
            path: path.to_path_buf(),
            reason: format!("aseprite frame {frame_idx} layer chunk shorter than 18 bytes"),
        });
    }
    let flags = read_u16(data, 0);
    let layer_type = read_u16(data, 2);
    let child_level = read_u16(data, 4);
    let blend_mode = read_u16(data, 10);
    let raw_opacity = data[12];
    let opacity = if layer_opacity_valid {
        raw_opacity
    } else {
        255
    };
    let is_background = (flags & 8) != 0;
    let visible = (flags & 1) != 0;

    // Walk backward to propagate parent group visibility and detect unsupported group compositing.
    let mut effective_visible = visible;
    let mut has_unsupported_group_effect = false;
    if child_level > 0 && effective_visible {
        let mut target_level = child_level;
        for parent in prev_layers.iter().rev() {
            if parent.child_level < target_level {
                if !parent.effective_visible {
                    effective_visible = false;
                    break;
                }
                if parent.layer_type == 1
                    && (parent.blend_mode != 0
                        || (group_blend_opacity_valid && parent.opacity < 255))
                {
                    has_unsupported_group_effect = true;
                }
                target_level = parent.child_level;
                if target_level == 0 {
                    break;
                }
            }
        }
    }

    Ok(LayerInfo {
        layer_type,
        blend_mode,
        opacity,
        child_level,
        is_background,
        effective_visible,
        has_unsupported_group_effect,
    })
}

#[allow(clippy::too_many_arguments)]
fn parse_cel(
    data: &[u8],
    color_depth: u16,
    layers: &[LayerInfo],
    prev_frames: &[FrameData],
    frame_idx: usize,
    max_buffer_bytes: usize,
    doc_budget: u128,
    cumulative_cel_bytes: &mut u128,
    path: &Path,
) -> Result<Option<RawCel>> {
    let err = |msg: String| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: format!("aseprite frame {frame_idx} cel: {msg}"),
    };
    if data.len() < 16 {
        return Err(err("chunk shorter than 16-byte cel header".into()));
    }
    let layer_index = read_u16(data, 0) as usize;
    let x = read_i16(data, 2);
    let y = read_i16(data, 4);
    let opacity = data[6];
    let cel_type = read_u16(data, 7);
    let z_index = read_i16(data, 9);

    let layer_visible = layers.get(layer_index).is_some_and(|l| l.effective_visible);

    match cel_type {
        // Linked cel: share raw pixel data (`Arc::clone`) from an earlier frame on the same layer.
        1 => {
            if data.len() < 18 {
                return Err(err(format!(
                    "linked cel on layer {layer_index} shorter than 18 bytes"
                )));
            }
            let link_frame = read_u16(data, 16) as usize;
            let Some(frame_data) = prev_frames.get(link_frame) else {
                return Err(err(format!(
                    "linked cel on layer {layer_index} references invalid frame {link_frame}"
                )));
            };
            let Some(src) = frame_data
                .cels
                .iter()
                .find(|c| c.layer_index == layer_index)
            else {
                return Err(err(format!(
                    "linked cel on layer {layer_index} cannot find source cel in frame {link_frame}"
                )));
            };
            Ok(Some(RawCel {
                layer_index,
                x,
                y,
                opacity,
                z_index,
                width: src.width,
                height: src.height,
                raw_pixels: Arc::clone(&src.raw_pixels),
            }))
        }
        // Raw (0) or Zlib-compressed (2) image cel.
        0 | 2 => {
            if data.len() < 20 {
                return Err(err(format!(
                    "image cel on layer {layer_index} shorter than 20 bytes"
                )));
            }
            let cw = read_u16(data, 16);
            let ch = read_u16(data, 18);
            if cw == 0 || ch == 0 {
                return Ok(None);
            }
            let src_bpp: usize = match color_depth {
                32 => 4,
                16 => 2,
                8 => 1,
                _ => return Err(err(format!("unsupported color depth {color_depth}"))),
            };
            let pixel_count = (cw as usize).saturating_mul(ch as usize);
            let expected_src_bytes = pixel_count.saturating_mul(src_bpp);
            let expected_rgba_bytes = (pixel_count as u128) * 4;
            if expected_rgba_bytes > max_buffer_bytes as u128 {
                return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
                    requested: expected_rgba_bytes,
                    limit: max_buffer_bytes,
                }
                .into());
            }
            let next_cum = cumulative_cel_bytes.saturating_add(expected_src_bytes as u128);
            if next_cum > doc_budget {
                return Err(tex_packer_core::TexPackerError::AllocationLimitExceeded {
                    requested: next_cum,
                    limit: max_buffer_bytes,
                }
                .into());
            }
            *cumulative_cel_bytes = next_cum;

            let raw_pixels: Arc<[u8]> = if cel_type == 0 {
                if data.len() < 20 + expected_src_bytes {
                    return Err(err(format!(
                        "truncated raw cel pixel payload on layer {layer_index}"
                    )));
                }
                Arc::from(&data[20..20 + expected_src_bytes])
            } else {
                let mut decoder =
                    ZlibDecoder::new(&data[20..]).take((expected_src_bytes + 1) as u64);
                let mut decompressed = Vec::new();
                decompressed
                    .try_reserve_exact(expected_src_bytes)
                    .map_err(
                        |_| tex_packer_core::TexPackerError::AllocationLimitExceeded {
                            requested: expected_src_bytes as u128,
                            limit: max_buffer_bytes,
                        },
                    )?;
                decoder.read_to_end(&mut decompressed).map_err(|e| {
                    err(format!(
                        "zlib cel decompression failed on layer {layer_index}: {e}"
                    ))
                })?;
                if decompressed.len() != expected_src_bytes {
                    return Err(err(format!(
                        "decompressed cel size {} != expected {expected_src_bytes} on layer {layer_index}",
                        decompressed.len()
                    )));
                }
                Arc::from(decompressed)
            };

            Ok(Some(RawCel {
                layer_index,
                x,
                y,
                opacity,
                z_index,
                width: cw,
                height: ch,
                raw_pixels,
            }))
        }
        // Tilemap (3) or unknown cel types: reject if visible so pixels are never silently dropped.
        other => {
            if layer_visible {
                return Err(err(format!(
                    "visible layer {layer_index} uses unsupported cel type {other} (convert tilemap layers to regular image layers before packing)"
                )));
            }
            Ok(None)
        }
    }
}

#[inline]
fn decode_cel_pixel_rgba(
    raw: &[u8],
    pixel_idx: usize,
    color_depth: u16,
    palette: &[[u8; 4]; 256],
    transparent_index: u8,
    is_background: bool,
) -> [u8; 4] {
    match color_depth {
        32 => {
            let off = pixel_idx * 4;
            [raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]
        }
        16 => {
            let off = pixel_idx * 2;
            let v = raw[off];
            [v, v, v, raw[off + 1]]
        }
        8 => {
            let idx = raw[pixel_idx];
            if !is_background && idx == transparent_index {
                [0, 0, 0, 0]
            } else {
                palette[idx as usize]
            }
        }
        _ => [0, 0, 0, 0],
    }
}

fn composite_cel_over(
    canvas: &mut PixelBuffer,
    cel: &RawCel,
    color_depth: u16,
    palette: &[[u8; 4]; 256],
    transparent_index: u8,
    is_background: bool,
    opacity: u8,
) {
    let dst_w = canvas.width() as i32;
    let dst_h = canvas.height() as i32;
    let cw = cel.width as i32;
    let ch = cel.height as i32;
    let stride = canvas.stride();
    let dst_bytes = canvas.bytes_mut();

    for sy in 0..ch {
        let dy = cel.y as i32 + sy;
        if dy < 0 || dy >= dst_h {
            continue;
        }
        let dst_row = dy as usize * stride;
        let src_row_px = sy as usize * cw as usize;
        for sx in 0..cw {
            let dx = cel.x as i32 + sx;
            if dx < 0 || dx >= dst_w {
                continue;
            }
            let [sr, sg, sb, src_a] = decode_cel_pixel_rgba(
                &cel.raw_pixels,
                src_row_px + sx as usize,
                color_depth,
                palette,
                transparent_index,
                is_background,
            );
            let sa = ((src_a as u16 * opacity as u16 + 127) / 255) as u8;
            if sa == 0 {
                continue;
            }
            let doff = dst_row + dx as usize * 4;
            let da = dst_bytes[doff + 3];
            if sa == 255 || da == 0 {
                dst_bytes[doff] = sr;
                dst_bytes[doff + 1] = sg;
                dst_bytes[doff + 2] = sb;
                dst_bytes[doff + 3] = sa;
                continue;
            }
            // Straight-alpha Porter-Duff source-over compositing.
            let saf = sa as f32 / 255.0;
            let daf = da as f32 / 255.0;
            let out_a = saf + daf * (1.0 - saf);
            if out_a > 1e-6 {
                let blend = |s: u8, d: u8| -> u8 {
                    let v = (s as f32 * saf + d as f32 * daf * (1.0 - saf)) / out_a;
                    v.round().clamp(0.0, 255.0) as u8
                };
                dst_bytes[doff] = blend(sr, dst_bytes[doff]);
                dst_bytes[doff + 1] = blend(sg, dst_bytes[doff + 1]);
                dst_bytes[doff + 2] = blend(sb, dst_bytes[doff + 2]);
                dst_bytes[doff + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn parse_tags(
    data: &[u8],
    frame_count: usize,
    out: &mut Vec<AsepriteTag>,
    frame_idx: usize,
    path: &Path,
) -> Result<()> {
    let err = |msg: String| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: format!("aseprite frame {frame_idx} tags 0x2018: {msg}"),
    };
    if data.len() < 10 {
        return Err(err("chunk shorter than 10-byte header".into()));
    }
    let count = read_u16(data, 0) as usize;
    let mut pos = 10usize;
    for tag_i in 0..count {
        if pos + 19 > data.len() {
            return Err(err(format!("truncated tag entry {tag_i}")));
        }
        let from_frame = read_u16(data, pos) as usize;
        let to_frame = read_u16(data, pos + 2) as usize;
        let direction = match data[pos + 4] {
            0 => AnimationDirection::Forward,
            1 => AnimationDirection::Reverse,
            2 => AnimationDirection::PingPong,
            3 => AnimationDirection::PingPongReverse,
            other => {
                return Err(err(format!(
                    "tag {tag_i} has unknown animation direction {other}"
                )));
            }
        };
        let repeat_raw = read_u16(data, pos + 5) as u32;
        let repeat = if repeat_raw == 0 {
            None
        } else {
            Some(repeat_raw)
        };
        let name_len = read_u16(data, pos + 17) as usize;
        pos += 19;
        if pos.checked_add(name_len).is_none_or(|e| e > data.len()) {
            return Err(err(format!("truncated tag {tag_i} name")));
        }
        let name = String::from_utf8_lossy(&data[pos..pos + name_len]).into_owned();
        pos += name_len;

        if from_frame > to_frame || to_frame >= frame_count {
            return Err(err(format!(
                "tag '{name}' frame range {from_frame}..={to_frame} out of bounds (frames={frame_count})"
            )));
        }
        if !name.trim().is_empty() {
            out.push(AsepriteTag {
                name,
                from_frame,
                to_frame,
                direction,
                repeat,
            });
        }
    }
    Ok(())
}

fn parse_slice(
    data: &[u8],
    canvas_w: u32,
    canvas_h: u32,
    frame_idx: usize,
    path: &Path,
) -> Result<SliceTrack> {
    let err = |msg: String| PipelineError::Decode {
        path: path.to_path_buf(),
        reason: format!("aseprite frame {frame_idx} slice 0x2022: {msg}"),
    };
    if data.len() < 14 {
        return Err(err("chunk shorter than 14-byte header".into()));
    }
    let key_count = read_u32(data, 0) as usize;
    let flags = read_u32(data, 4);
    let name_len = read_u16(data, 12) as usize;
    let mut pos = 14usize
        .checked_add(name_len)
        .ok_or_else(|| err("slice name offset overflow".into()))?;
    if pos > data.len() {
        return Err(err("truncated slice name".into()));
    }

    let mut keys = Vec::with_capacity(key_count.min(MAX_FRAMES));
    for k_idx in 0..key_count {
        if pos + 20 > data.len() {
            return Err(err(format!("truncated slice key {k_idx} header")));
        }
        let frame_num = read_u32(data, pos);
        let ox = read_i32(data, pos + 4) as i64;
        let oy = read_i32(data, pos + 8) as i64;
        let _sw = read_u32(data, pos + 12) as i64;
        let _sh = read_u32(data, pos + 16) as i64;
        pos += 20;

        let mut nine_slice = None;
        if (flags & 1) != 0 {
            if pos + 16 > data.len() {
                return Err(err(format!("truncated slice key {k_idx} 9-patch rect")));
            }
            let cx = read_i32(data, pos) as i64;
            let cy = read_i32(data, pos + 4) as i64;
            let cw = read_u32(data, pos + 8) as i64;
            let ch = read_u32(data, pos + 12) as i64;
            pos += 16;

            // Convert slice-local 9-patch center rectangle to full canvas inset coordinates!
            let abs_left = ox + cx;
            let abs_top = oy + cy;
            let abs_right_edge = abs_left + cw;
            let abs_bottom_edge = abs_top + ch;
            let cw_i64 = canvas_w as i64;
            let ch_i64 = canvas_h as i64;
            if abs_left >= 0
                && abs_top >= 0
                && abs_right_edge <= cw_i64
                && abs_bottom_edge <= ch_i64
            {
                let left = abs_left as u32;
                let top = abs_top as u32;
                let right = (cw_i64 - abs_right_edge) as u32;
                let bottom = (ch_i64 - abs_bottom_edge) as u32;
                nine_slice = Some([left, top, right, bottom]);
            }
        }

        let mut pivot = None;
        if (flags & 2) != 0 {
            if pos + 8 > data.len() {
                return Err(err(format!("truncated slice key {k_idx} pivot")));
            }
            let px = read_i32(data, pos) as i64;
            let py = read_i32(data, pos + 4) as i64;
            pos += 8;
            if canvas_w > 0 && canvas_h > 0 {
                let abs_x = (ox + px) as f32;
                let abs_y = (oy + py) as f32;
                pivot = Some([abs_x / canvas_w as f32, abs_y / canvas_h as f32]);
            }
        }

        keys.push(SliceKey {
            frame_num,
            pivot,
            nine_slice,
        });
    }

    Ok(SliceTrack { keys })
}

#[inline]
fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_i16(b: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn read_i32(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
