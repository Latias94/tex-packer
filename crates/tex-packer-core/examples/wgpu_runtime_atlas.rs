//! Reference `wgpu`-style GPU backend bridge for [`RuntimeAtlas`].
//!
//! Demonstrates every production detail needed by a real game engine (such as Nara):
//! 1. Lazy in-place CJK glyph atlas growth (`64x64 -> 128x128 -> 256x256`) via
//!    [`AtlasUpdate::ResizePage`] (`copy_texture_to_texture` preserving top-left texels + filling
//!    newly exposed area with each channel's `default_fill`).
//! 2. Exact `wgpu::COPY_BYTES_PER_ROW_ALIGNMENT` (256-byte) upload row padding via
//!    [`align_upload_rows`] staged onto ONE `wgpu::CommandEncoder` (`copy_buffer_to_texture`)
//!    so `CreatePage`, `ResizePage`, `Copy`, `Clear`, and `Upload` execute in strict FIFO order
//!    (avoiding `queue.write_texture` overtaking earlier `encoder.copy_texture_to_texture`!).
//! 3. Synchronized multi-channel PBR dynamic pages (`albedo` + `normal`) with omitted-channel
//!    default reset on slot reuse.
//! 4. Monotonic frame-clock LRU cache eviction (`begin_frame` / `touch` / `evict_lru`) combined
//!    with GPU submission fence reclamation (`advance_fence`).
//!
//! This example compiles with zero `wgpu` crate overhead using a software mock GPU that executes
//! every staging-buffer upload, clear, copy, and resize and asserts the final texels.

use std::collections::HashMap;

use tex_packer_core::runtime::{
    AtlasUpdate, PageHandle, RuntimeAtlas, RuntimeAtlasOptions, WGPU_COPY_BYTES_PER_ROW_ALIGNMENT,
    align_upload_rows,
};
use tex_packer_core::{
    ChannelSpec, Extent, NormalRotation, PixelBuffer, PixelFormat, PixelView, Rect, UvOrigin,
};

#[derive(Debug)]
struct MockGpuPage {
    size: Extent,
    /// Simulated per-channel GPU texture memory (exact texel fidelity check).
    channels: Vec<PixelBuffer>,
}

/// Applies drained [`AtlasUpdate`] commands in strict FIFO order using a single command-encoder
/// staging model (in real `wgpu`: upload aligned bytes into a staging `wgpu::Buffer`, then record
/// `encoder.copy_buffer_to_texture`, `encoder.copy_texture_to_texture`, etc. on the SAME
/// `wgpu::CommandEncoder` before one `queue.submit([encoder.finish()])` so copies and uploads
/// never reorder against `queue.write_texture`!).
fn apply_updates_fifo(
    pages: &mut HashMap<PageHandle, MockGpuPage>,
    channels: &[ChannelSpec],
    updates: Vec<AtlasUpdate>,
) -> Result<(), Box<dyn std::error::Error>> {
    for cmd in updates {
        match cmd {
            AtlasUpdate::CreatePage {
                page,
                size,
                channel_count,
                ..
            } => {
                // In wgpu: create `channel_count` textures (`TEXTURE_BINDING | COPY_DST | COPY_SRC`)
                // and initialize each channel to `channels[ch].default_fill` via staging copy/clear.
                assert_eq!(channel_count, channels.len());
                let mut bufs = Vec::with_capacity(channel_count);
                for ch in channels {
                    let mut buf = PixelBuffer::new_zeroed(
                        size,
                        ch.format,
                        ch.semantic.color_space(),
                        64 * 1024 * 1024,
                    )?;
                    buf.fill_rect_semantic(
                        Rect::from_extent(0, 0, size),
                        ch.default_fill,
                        ch.semantic.normal_rotation().is_some(),
                    );
                    bufs.push(buf);
                }
                pages.insert(
                    page,
                    MockGpuPage {
                        size,
                        channels: bufs,
                    },
                );
            }
            AtlasUpdate::ResizePage {
                page,
                old_size,
                new_size,
                channel_count,
                ..
            } => {
                // In wgpu: for each ch in 0..channel_count:
                //   let next = device.create_texture(new_size);
                //   initialize `next` to `channels[ch].default_fill`, then
                //   encoder.copy_texture_to_texture(old -> next, old_size);
                let entry = pages.get_mut(&page).expect("resized page must exist");
                assert_eq!(entry.size, old_size);
                assert_eq!(entry.channels.len(), channel_count);
                for (ch_idx, ch) in channels.iter().enumerate() {
                    let mut next = PixelBuffer::new_zeroed(
                        new_size,
                        ch.format,
                        ch.semantic.color_space(),
                        64 * 1024 * 1024,
                    )?;
                    next.fill_rect_semantic(
                        Rect::from_extent(0, 0, new_size),
                        ch.default_fill,
                        ch.semantic.normal_rotation().is_some(),
                    );
                    copy_rect_into(
                        &entry.channels[ch_idx],
                        0,
                        0,
                        old_size.width(),
                        old_size.height(),
                        &mut next,
                        0,
                        0,
                    );
                    entry.channels[ch_idx] = next;
                }
                entry.size = new_size;
            }
            AtlasUpdate::Upload {
                page,
                channel_index,
                rect,
                pixels,
            } => {
                let bpp = pixels.format().bytes_per_pixel();
                let (aligned, bytes_per_row) = align_upload_rows(
                    pixels.bytes(),
                    pixels.width(),
                    pixels.height(),
                    bpp,
                    WGPU_COPY_BYTES_PER_ROW_ALIGNMENT,
                )?;
                assert_eq!(
                    bytes_per_row as usize % WGPU_COPY_BYTES_PER_ROW_ALIGNMENT,
                    0
                );
                // In wgpu: write `&aligned` into a staging buffer slice and record
                // `encoder.copy_buffer_to_texture(...)` on the active command encoder so it stays
                // strictly ordered after any prior `Copy` / `ResizePage` on the same encoder.
                let entry = pages.get_mut(&page).expect("upload target page must exist");
                let dst = &mut entry.channels[channel_index];
                let dst_stride = dst.stride();
                let row_bytes = rect.w as usize * bpp;
                for row in 0..rect.h as usize {
                    let src_off = row * bytes_per_row as usize;
                    let dst_off = (rect.y as usize + row) * dst_stride + rect.x as usize * bpp;
                    dst.bytes_mut()[dst_off..dst_off + row_bytes]
                        .copy_from_slice(&aligned[src_off..src_off + row_bytes]);
                }
            }
            AtlasUpdate::Copy {
                src_page,
                src_rect,
                dst_page,
                dst_rect,
            } => {
                // In wgpu: issue `encoder.copy_texture_to_texture` for EVERY channel `0..channels.len()`.
                assert_eq!((src_rect.w, src_rect.h), (dst_rect.w, dst_rect.h));
                let mut snapshots = Vec::with_capacity(channels.len());
                {
                    let src_entry = pages.get(&src_page).expect("copy src page must exist");
                    for ch_buf in &src_entry.channels {
                        let bpp = ch_buf.format().bytes_per_pixel();
                        let mut tile = vec![0u8; src_rect.w as usize * src_rect.h as usize * bpp];
                        for row in 0..src_rect.h as usize {
                            let s_off = (src_rect.y as usize + row) * ch_buf.stride()
                                + src_rect.x as usize * bpp;
                            let d_off = row * src_rect.w as usize * bpp;
                            tile[d_off..d_off + src_rect.w as usize * bpp].copy_from_slice(
                                &ch_buf.bytes()[s_off..s_off + src_rect.w as usize * bpp],
                            );
                        }
                        snapshots.push((bpp, tile));
                    }
                }
                let dst_entry = pages.get_mut(&dst_page).expect("copy dst page must exist");
                for (ch_idx, (bpp, tile)) in snapshots.into_iter().enumerate() {
                    let dst = &mut dst_entry.channels[ch_idx];
                    let row_bytes = dst_rect.w as usize * bpp;
                    for row in 0..dst_rect.h as usize {
                        let s_off = row * row_bytes;
                        let d_off =
                            (dst_rect.y as usize + row) * dst.stride() + dst_rect.x as usize * bpp;
                        dst.bytes_mut()[d_off..d_off + row_bytes]
                            .copy_from_slice(&tile[s_off..s_off + row_bytes]);
                    }
                }
            }
            AtlasUpdate::Clear {
                page,
                channel_index,
                rect,
                color,
            } => {
                // In wgpu: record a staging copy or render-pass clear of `rect` with `color`.
                let entry = pages.get_mut(&page).expect("clear target page must exist");
                let dst = &mut entry.channels[channel_index];
                let is_normal = channels[channel_index].semantic.normal_rotation().is_some();
                dst.fill_rect_semantic(rect, color, is_normal);
            }
            AtlasUpdate::DestroyPage { page } => {
                pages.remove(&page);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn copy_rect_into(
    src: &PixelBuffer,
    sx: u32,
    sy: u32,
    w: u32,
    h: u32,
    dst: &mut PixelBuffer,
    dx: u32,
    dy: u32,
) {
    let bpp = src.format().bytes_per_pixel();
    let row_bytes = w as usize * bpp;
    for row in 0..h as usize {
        let s_off = (sy as usize + row) * src.stride() + sx as usize * bpp;
        let d_off = (dy as usize + row) * dst.stride() + dx as usize * bpp;
        dst.bytes_mut()[d_off..d_off + row_bytes]
            .copy_from_slice(&src.bytes()[s_off..s_off + row_bytes]);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Part 1: CJK dynamic glyph atlas with lazy growth + frame-based LRU eviction.
    let mut glyphs = RuntimeAtlas::new(RuntimeAtlasOptions::glyph_atlas(
        Extent::new(64, 64)?,
        Extent::new(256, 256)?,
    ))?;
    let mut glyph_gpu = HashMap::new();

    glyphs.begin_frame(1);
    let g_old = glyphs.insert_keyed("U+4E00", PixelView::from_r8(20, 20, &[200u8; 400])?)?;
    glyphs.begin_frame(10);
    let g_hot = glyphs.insert_keyed("U+4E01", PixelView::from_r8(20, 20, &[255u8; 400])?)?;
    glyphs.touch(g_hot);

    // Evict glyphs idle for >= 5 frames, releasing their slots once GPU fence #10 finishes.
    let evicted = glyphs.evict_lru(8, 5, 10);
    assert_eq!(evicted, vec![g_old]);
    assert_eq!(glyphs.advance_fence(10), 1);
    let glyph_updates = glyphs.drain_updates();
    apply_updates_fifo(&mut glyph_gpu, glyphs.channels(), glyph_updates)?;

    let live = glyphs.resolve(g_hot).expect("hot glyph stays resident");
    let gpu_page = &glyph_gpu[&live.page].channels[0];
    assert_eq!(
        gpu_page
            .as_view()
            .pixel_rgba(live.content.x, live.content.y)[0],
        255
    );
    let quad = live.uv_quad(UvOrigin::TopLeft);
    println!("Hot glyph UVs: {quad:?}, pages: {}", glyph_gpu.len());

    // Part 2: Synchronized multi-channel PBR dynamic decal atlas (Albedo + DirectX Normal),
    // verifying non-zero normal default_fill (`[128,128,255,255]`) on page creation & slot reuse.
    let channels = vec![
        ChannelSpec::albedo(),
        ChannelSpec {
            name: "normal".into(),
            format: PixelFormat::Rgba8,
            semantic: tex_packer_core::ChannelSemantic::TangentNormal {
                rotation: NormalRotation::SwizzleDirectX,
            },
            default_fill: [128, 128, 255, 255],
        },
    ];
    let mut pbr = RuntimeAtlas::new(RuntimeAtlasOptions::multi_channel(
        Extent::new(64, 64)?,
        channels,
    ))?;
    let mut pbr_gpu = HashMap::new();
    let alb = [220u8; 32 * 32 * 4];
    let nrm = [200u8, 60, 240, 255].repeat(32 * 32);
    let decal = pbr.insert_channels(
        Some("scorch_01".into()),
        &[
            ("albedo", PixelView::from_rgba8(32, 32, &alb)?),
            ("normal", PixelView::from_rgba8(32, 32, &nrm)?),
        ],
    )?;
    let updates1 = pbr.drain_updates();
    apply_updates_fifo(&mut pbr_gpu, pbr.channels(), updates1)?;
    let r1 = pbr.resolve(decal).expect("decal resident");
    assert_eq!(
        pbr_gpu[&r1.page].channels[1]
            .as_view()
            .pixel_rgba(r1.content.x, r1.content.y),
        [200, 60, 240, 255]
    );

    // Evict and reuse with albedo-only insert -> normal channel must reset to flat [128,128,255,255]!
    assert!(pbr.evict_immediate(decal));
    let decal2 = pbr.insert_channels(
        Some("flat_sticker".into()),
        &[("albedo", PixelView::from_rgba8(32, 32, &alb)?)],
    )?;
    let updates2 = pbr.drain_updates();
    apply_updates_fifo(&mut pbr_gpu, pbr.channels(), updates2)?;
    let r2 = pbr.resolve(decal2).expect("reused decal resident");
    assert_eq!(
        pbr_gpu[&r2.page].channels[1]
            .as_view()
            .pixel_rgba(r2.content.x, r2.content.y),
        [128, 128, 255, 255]
    );
    println!("PBR runtime atlas channels: {}", pbr.channels().len());
    Ok(())
}
