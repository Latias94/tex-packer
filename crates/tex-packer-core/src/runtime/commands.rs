use super::*;

/// Standard WebGPU / `wgpu` row-pitch alignment (`COPY_BYTES_PER_ROW_ALIGNMENT = 256`).
pub const WGPU_COPY_BYTES_PER_ROW_ALIGNMENT: usize = 256;

/// Pads tightly-packed upload pixels so every row begins on a multiple of `row_align` bytes
/// (use [`WGPU_COPY_BYTES_PER_ROW_ALIGNMENT`] for `wgpu` buffer-to-texture copies).
///
/// Returns zero-padded bytes and the row pitch in bytes. Rejects zero parameters,
/// short input, size overflow and failed allocations. `bpp` is bytes per pixel.
///
/// ```
/// use tex_packer_core::runtime::{align_upload_rows, WGPU_COPY_BYTES_PER_ROW_ALIGNMENT};
///
/// let (data, pitch) = align_upload_rows(&[1, 2, 3, 4], 2, 2, 1, WGPU_COPY_BYTES_PER_ROW_ALIGNMENT)?;
/// assert_eq!(pitch, 256);
/// assert_eq!(&data[256..258], &[3, 4]);
/// # Ok::<(), tex_packer_core::TexPackerError>(())
/// ```
pub fn align_upload_rows(
    pixels: &[u8],
    width: u32,
    height: u32,
    bpp: usize,
    row_align: usize,
) -> Result<(Vec<u8>, u32)> {
    if width == 0 || height == 0 || bpp == 0 || row_align == 0 {
        return Err(TexPackerError::InvalidPixelBuffer {
            reason: "align_upload_rows requires non-zero width, height, bpp, and row_align".into(),
        });
    }
    let unpadded =
        (width as usize)
            .checked_mul(bpp)
            .ok_or_else(|| TexPackerError::InvalidPixelBuffer {
                reason: "upload row byte length overflow".into(),
            })?;
    let expected = unpadded.checked_mul(height as usize).ok_or_else(|| {
        TexPackerError::InvalidPixelBuffer {
            reason: "upload buffer byte length overflow".into(),
        }
    })?;
    if pixels.len() < expected {
        return Err(TexPackerError::InvalidPixelBuffer {
            reason: format!(
                "upload slice length {} is smaller than required {expected} bytes",
                pixels.len()
            ),
        });
    }
    let rem = unpadded % row_align;
    let padded = if rem == 0 {
        unpadded
    } else {
        unpadded
            .checked_add(row_align - rem)
            .ok_or_else(|| TexPackerError::InvalidPixelBuffer {
                reason: "aligned row pitch overflow".into(),
            })?
    };
    let bytes_per_row = u32::try_from(padded).map_err(|_| TexPackerError::InvalidPixelBuffer {
        reason: "aligned bytes_per_row exceeds u32::MAX".into(),
    })?;
    if padded == unpadded {
        if expected > isize::MAX as usize {
            return Err(TexPackerError::AllocationLimitExceeded {
                requested: expected as u128,
                limit: isize::MAX as usize,
            });
        }
        let mut out = Vec::new();
        out.try_reserve_exact(expected)
            .map_err(|_| TexPackerError::AllocationLimitExceeded {
                requested: expected as u128,
                limit: isize::MAX as usize,
            })?;
        out.extend_from_slice(&pixels[..expected]);
        return Ok((out, bytes_per_row));
    }
    let total =
        padded
            .checked_mul(height as usize)
            .ok_or_else(|| TexPackerError::InvalidPixelBuffer {
                reason: "aligned upload buffer byte size overflow".into(),
            })?;
    if total > isize::MAX as usize {
        return Err(TexPackerError::AllocationLimitExceeded {
            requested: total as u128,
            limit: isize::MAX as usize,
        });
    }
    let mut out = Vec::new();
    out.try_reserve_exact(total)
        .map_err(|_| TexPackerError::AllocationLimitExceeded {
            requested: total as u128,
            limit: isize::MAX as usize,
        })?;
    out.resize(total, 0);
    for row in 0..height as usize {
        let src = &pixels[row * unpadded..(row + 1) * unpadded];
        let dst = &mut out[row * padded..row * padded + unpadded];
        dst.copy_from_slice(src);
    }
    Ok((out, bytes_per_row))
}

/// GPU command-stream mutation emitted by [`RuntimeAtlas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtlasUpdate {
    /// Create a texture per channel using [`RuntimeAtlas::channels`] for individual formats and fills.
    CreatePage {
        /// Identity to bind to the new texture set.
        page: PageHandle,
        /// Initial dimensions of each texture in pixels.
        size: Extent,
        /// Storage format of the primary channel.
        format: PixelFormat,
        /// Transfer space of the primary channel.
        color_space: ColorSpace,
        /// Primary channel background as RGBA8.
        background: [u8; 4],
        /// Number of synchronized channel textures belonging to `page` (`1` for single-channel,
        /// matching [`RuntimeAtlas::channels`] for multi-channel PBR atlases).
        channel_count: usize,
    },
    /// In-place top-left-preserving page expansion (e.g. `512×512 -> 1024×1024 -> 2048×2048`).
    ///
    /// GPU backends should allocate `channel_count` new `new_size` textures initialized to each
    /// channel's `default_fill`, issue a `copy_texture_to_texture` from the old
    /// `(0, 0, old_size.w, old_size.h)` to `(0, 0)` of each new texture, and bind them under the
    /// same `page` handle. All existing pixel `Rect`s and [`Handle`]s remain valid without repack.
    ResizePage {
        /// Existing identity to retain after replacing the textures.
        page: PageHandle,
        /// Dimensions of the top-left area to copy, in pixels.
        old_size: Extent,
        /// Expanded dimensions of each texture in pixels.
        new_size: Extent,
        /// Storage format of the primary channel.
        format: PixelFormat,
        /// Transfer space of the primary channel.
        color_space: ColorSpace,
        /// Primary channel background as RGBA8.
        background: [u8; 4],
        /// Number of channel textures to resize together.
        channel_count: usize,
    },
    /// Write a packed pixel patch into one channel texture.
    Upload {
        /// Target texture page.
        page: PageHandle,
        /// Zero-based index in [`RuntimeAtlas::channels`].
        channel_index: usize,
        /// Destination rectangle in page pixels.
        rect: Rect,
        /// Row-major patch matching the destination dimensions.
        pixels: PixelBuffer,
    },
    /// Copies `src_rect` from `src_page` into `dst_rect` on `dst_page` across ALL synchronized channels.
    Copy {
        /// Page to read before releasing the old textures.
        src_page: PageHandle,
        /// Source rectangle in pixels on `src_page`.
        src_rect: Rect,
        /// Page receiving the relocated pixels.
        dst_page: PageHandle,
        /// Destination rectangle in pixels on `dst_page`.
        dst_rect: Rect,
    },
    /// Fill a rectangle with the channel background, for example after eviction.
    Clear {
        /// Page containing the released allocation.
        page: PageHandle,
        /// Zero-based index in [`RuntimeAtlas::channels`].
        channel_index: usize,
        /// Area to fill in page pixels.
        rect: Rect,
        /// Background fill in RGBA8, converted to the channel format.
        color: [u8; 4],
    },
    /// Destroys all channel GPU textures belonging to `page`.
    DestroyPage {
        /// Page whose textures may be released.
        page: PageHandle,
    },
}

use crate::sampling::{
    AlphaMaskRef, BleedScratch, alpha_bleed_rgba, dilate_masked_channel_ref, premultiply_rgba,
};

/// Disjoint horizontal caps and vertical sides around a contained patch.
fn margins(outer: Rect, inner: Rect) -> impl Iterator<Item = Rect> {
    debug_assert!(outer.contains(&inner));
    let right = inner.x + inner.w;
    let bottom = inner.y + inner.h;
    [
        Rect::new(outer.x, outer.y, outer.w, inner.y - outer.y),
        Rect::new(outer.x, bottom, outer.w, outer.y + outer.h - bottom),
        Rect::new(outer.x, inner.y, inner.x - outer.x, inner.h),
        Rect::new(right, inner.y, outer.x + outer.w - right, inner.h),
    ]
    .into_iter()
    .filter(|r| !r.is_empty())
}

impl RuntimeAtlas {
    pub(super) fn clear_channel(&mut self, page_idx: usize, channel_index: usize, rect: Rect) {
        let ch = &self.channels[channel_index];
        let page = &mut self.pages[page_idx];
        if let Some(mirror) = page.cpu_mirrors.get_mut(channel_index) {
            mirror.fill_rect_semantic(
                rect,
                ch.default_fill,
                ch.semantic.normal_rotation().is_some(),
            );
        }
        self.updates.push(AtlasUpdate::Clear {
            page: page.handle,
            channel_index,
            rect,
            color: ch.default_fill,
        });
    }

    pub(super) fn clear_margins(
        &mut self,
        page_idx: usize,
        channel_index: usize,
        allocation: Rect,
        dirty: Rect,
    ) {
        for rect in margins(allocation, dirty) {
            self.clear_channel(page_idx, channel_index, rect);
        }
    }

    pub(super) fn upload_patch(
        &mut self,
        page_idx: usize,
        ch_idx: usize,
        dirty_rect: Rect,
        patch: PixelBuffer,
    ) {
        if let Some(mirror) = self.pages[page_idx].cpu_mirrors.get_mut(ch_idx) {
            let copied = blit(
                patch.as_view(),
                mirror,
                BlitParams {
                    src_rect: Rect::from_extent(0, 0, patch.size()),
                    dst_x: dirty_rect.x,
                    dst_y: dirty_rect.y,
                    orientation: Orientation::Upright,
                    extrude: 0,
                    gutter_mode: GutterMode::Transparent,
                    normal_rotation: None,
                },
            );
            debug_assert!(copied.is_ok(), "validated patch must fit the page mirror");
        }
        self.updates.push(AtlasUpdate::Upload {
            page: self.pages[page_idx].handle,
            channel_index: ch_idx,
            rect: dirty_rect,
            pixels: patch,
        });
    }

    pub(super) fn masks_secondary(&self) -> bool {
        self.options.alpha_bleed && self.options.mask_secondary_channels && self.channels.len() > 1
    }

    /// Convert and filter in logical orientation so rotated normals are swizzled only once.
    pub(super) fn stage_patch(
        &self,
        channel_index: usize,
        pixels: PixelView<'_>,
        primary: Option<PixelView<'_>>,
        content: Rect,
        orientation: Orientation,
    ) -> Result<(Rect, PixelBuffer)> {
        let ch_spec = &self.channels[channel_index];
        let semantic = ch_spec.semantic;
        let color = semantic == ChannelSemantic::ColorSrgb && ch_spec.format.has_alpha();
        let bleed = self.options.alpha_bleed && channel_index == 0 && color;
        let premultiply = self.options.premultiplied_alpha && color;
        let mask = primary.filter(|p| channel_index != 0 && p.format().has_alpha());
        let mut filtered;
        let pixels = if bleed || premultiply || mask.is_some() {
            filtered = PixelBuffer::new_zeroed(
                pixels.size(),
                ch_spec.format,
                semantic.color_space(),
                self.options.max_buffer_bytes,
            )?;
            blit(
                pixels,
                &mut filtered,
                BlitParams {
                    src_rect: Rect::from_extent(0, 0, pixels.size()),
                    dst_x: 0,
                    dst_y: 0,
                    orientation: Orientation::Upright,
                    extrude: 0,
                    gutter_mode: GutterMode::Transparent,
                    normal_rotation: semantic.normal_rotation(),
                },
            )?;
            let threshold = self.options.bleed_threshold;
            if bleed {
                alpha_bleed_rgba(&mut filtered, threshold);
            }
            if let Some(view) = mask {
                dilate_masked_channel_ref(
                    &mut filtered,
                    semantic,
                    AlphaMaskRef::View(view),
                    threshold,
                    &mut BleedScratch::new(),
                );
            }
            if premultiply {
                premultiply_rgba(&mut filtered);
            }
            filtered.as_view()
        } else {
            pixels
        };
        let extrude = self.options.spacing.extrude;
        let patch_x = content.x - extrude;
        let patch_y = content.y - extrude;
        let patch_w = content.w + extrude * 2;
        let patch_h = content.h + extrude * 2;
        // The blit covers the entire patch, including the clamped extrusion.
        let mut patch = PixelBuffer::new_zeroed(
            Extent::new(patch_w, patch_h)?,
            ch_spec.format,
            ch_spec.semantic.color_space(),
            self.options.max_buffer_bytes,
        )?;
        blit(
            pixels,
            &mut patch,
            BlitParams {
                src_rect: Rect::from_extent(0, 0, pixels.size()),
                dst_x: extrude,
                dst_y: extrude,
                orientation,
                extrude,
                gutter_mode: GutterMode::ClampEdge,
                normal_rotation: ch_spec.semantic.normal_rotation(),
            },
        )?;

        Ok((Rect::new(patch_x, patch_y, patch_w, patch_h), patch))
    }

    /// Overwrites the primary channel (`channel_index = 0`) of an existing live `handle` in-place
    /// and emits [`AtlasUpdate::Upload`].
    pub fn update(&mut self, handle: Handle, pixels: PixelView<'_>) -> Result<()> {
        self.update_channel(handle, 0, pixels)
    }

    /// Validates a channel update and builds its patch without mutating the atlas.
    fn prepare_channel_patch(
        &self,
        handle: Handle,
        channel_index: usize,
        pixels: PixelView<'_>,
        primary: Option<PixelView<'_>>,
    ) -> Result<(usize, Rect, PixelBuffer)> {
        if handle.owner != self.owner {
            return Err(TexPackerError::Runtime {
                reason: "handle does not belong to this RuntimeAtlas".into(),
            });
        }

        self.channels
            .get(channel_index)
            .ok_or_else(|| TexPackerError::InvalidChannel {
                reason: format!("runtime channel index {channel_index} out of bounds"),
            })?;
        let Some(entry) = self.entries.get(handle.slot as usize) else {
            return Err(TexPackerError::Runtime {
                reason: "handle slot out of bounds".into(),
            });
        };
        if !entry.active || entry.generation != handle.generation {
            return Err(TexPackerError::Runtime {
                reason: "cannot update an evicted or stale handle".into(),
            });
        }
        let expected_logical = match entry.orientation {
            Orientation::Upright => (entry.content.w, entry.content.h),
            Orientation::Rotated90Cw => (entry.content.h, entry.content.w),
        };
        if (pixels.width(), pixels.height()) != expected_logical {
            return Err(TexPackerError::Runtime {
                reason: format!(
                    "update pixels {}x{} do not match entry logical size {}x{}",
                    pixels.width(),
                    pixels.height(),
                    expected_logical.0,
                    expected_logical.1
                ),
            });
        }

        let (rect, patch) = self.stage_patch(
            channel_index,
            pixels,
            primary,
            entry.content,
            entry.orientation,
        )?;
        Ok((self.page_index_by_handle[&entry.page], rect, patch))
    }

    /// Replaces one channel of a live entry and emits [`AtlasUpdate::Upload`].
    /// The patch uses the existing placement and the channel’s normal rotation policy.
    pub fn update_channel(
        &mut self,
        handle: Handle,
        channel_index: usize,
        pixels: PixelView<'_>,
    ) -> Result<()> {
        let (idx, rect, patch) = self.prepare_channel_patch(handle, channel_index, pixels, None)?;
        // In-place updates keep the clean margins established at allocation.
        self.upload_patch(idx, channel_index, rect, patch);
        Ok(())
    }

    /// Overwrites multiple named channels of an existing live `handle` atomically (validating
    /// handle, uniqueness, dimensions, and allocation budgets for all channels before mutating any
    /// CPU mirror or emitting any [`AtlasUpdate::Upload`]).
    pub fn update_channels(
        &mut self,
        handle: Handle,
        channels: &[(&str, PixelView<'_>)],
    ) -> Result<()> {
        let mut seen = HashSet::with_capacity(channels.len());
        let mut staged = Vec::with_capacity(channels.len());
        let primary = if self.masks_secondary() {
            channels
                .iter()
                .find(|(name, _)| *name == self.channels[0].name)
                .map(|&(_, view)| view)
        } else {
            None
        };
        for &(name, view) in channels {
            let &ch_idx = self.channel_index_by_name.get(name).ok_or_else(|| {
                TexPackerError::InvalidChannel {
                    reason: format!("unknown runtime channel '{name}'"),
                }
            })?;
            if !seen.insert(ch_idx) {
                return Err(TexPackerError::InvalidChannel {
                    reason: format!("duplicate channel '{name}' in update_channels"),
                });
            }
            let (page_idx, dirty_rect, patch) =
                self.prepare_channel_patch(handle, ch_idx, view, primary)?;
            staged.push((ch_idx, page_idx, dirty_rect, patch));
        }

        for (channel, idx, rect, patch) in staged {
            self.upload_patch(idx, channel, rect, patch);
        }
        Ok(())
    }
}
