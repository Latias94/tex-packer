//! A live texture cache with synchronized channels and generational handles.
//!
//! Insert or allocate entries through [`RuntimeAtlas`], then process the commands
//! from [`RuntimeAtlas::drain_updates`] in order. The caller owns the GPU textures.
//! Re-resolve handles after growth or compaction. Growth preserves pixel rectangles
//! but changes normalized UVs, while compaction can move the rectangles too.
//!
//! Call [`RuntimeAtlas::begin_frame`] and [`RuntimeAtlas::touch`] to track recency.
//! [`RuntimeAtlas::evict_lru`] invalidates handles immediately. Advance the fence
//! with [`RuntimeAtlas::advance_fence`] once the GPU has finished using those pixels.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};

fn allocate_atlas_id() -> Result<u32> {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let mut id = NEXT.load(Ordering::Relaxed);
    loop {
        let next = id.checked_add(1).ok_or_else(|| TexPackerError::Runtime {
            reason: "runtime atlas ID space exhausted".into(),
        })?;
        match NEXT.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(id),
            Err(observed) => id = observed,
        }
    }
}

use tex_packer_layout::{
    AllocToken, DynamicAllocator, DynamicAllocatorKind, Extent, LayoutItem, LayoutOptions,
    Orientation, PageConstraint, Rect, RotationPolicy, Search, Spacing,
};

use crate::atlas::UvOrigin;
use crate::channel::{ChannelSemantic, ChannelSpec};
use crate::compositing::{BlitParams, blit};
use crate::error::{Result, TexPackerError};
use crate::pixel::{ColorSpace, DEFAULT_MAX_BUFFER_BYTES, PixelBuffer, PixelFormat, PixelView};
use crate::sampling::GutterMode;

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

/// Generational handle addressing one live entry in a [`RuntimeAtlas`].
///
/// Stale handles never alias newly allocated entries, and handles remain valid across
/// [`RuntimeAtlas::compact`] relocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Handle {
    // Process-local, scoped to this copy of the library. Never persist a handle.
    owner: u32,
    /// Index in the owning atlas entry table. Slots may be reused after eviction.
    pub slot: u32,
    /// Slot generation that distinguishes this entry from earlier occupants.
    pub generation: u32,
}

/// Stable GPU texture page handle emitted in [`AtlasUpdate`] commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageHandle(pub u32);

/// Zero-allocation resolved placement returned by [`RuntimeAtlas::resolve`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveRegion {
    /// Texture page shared by all channels of the entry.
    pub page: PageHandle,
    /// Full page dimensions in pixels at lookup time.
    pub page_size: Extent,
    /// Page resize revision at lookup time. Refresh cached UVs when it changes.
    pub page_revision: u64,
    /// Oriented content rectangle in page pixels, excluding spacing.
    pub content: Rect,
    /// Reserved page pixels including gutters, padding and allocator rounding.
    pub allocation: Rect,
    /// Rotation applied to the source on upload.
    pub orientation: Orientation,
    /// Normalized GPU UV bounds `[u0, v0, u1, v1]` (`UvOrigin::TopLeft`).
    pub uv: [f32; 4],
}

impl LiveRegion {
    /// Returns the 4 corner UVs `[TopLeft, TopRight, BottomRight, BottomLeft]` in logical
    /// upright order, automatically permuting corners for [`Orientation::Rotated90Cw`].
    #[inline]
    pub fn uv_quad(&self, origin: UvOrigin) -> [[f32; 2]; 4] {
        let [u0, v0_tl, u1, v1_tl] = self.uv;
        let (vt, vb) = match origin {
            UvOrigin::TopLeft => (v0_tl, v1_tl),
            UvOrigin::BottomLeft => (1.0 - v0_tl, 1.0 - v1_tl),
        };
        match self.orientation {
            Orientation::Upright => [[u0, vt], [u1, vt], [u1, vb], [u0, vb]],
            Orientation::Rotated90Cw => [[u1, vt], [u1, vb], [u0, vb], [u0, vt]],
        }
    }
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

/// Live telemetry for a [`RuntimeAtlas`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RuntimeStats {
    /// Current page count, excluding retired pages.
    pub num_pages: usize,
    /// Number of entries still resolvable by handle.
    pub live_entries: usize,
    /// Evicted entries awaiting fence completion.
    pub deferred_evictions: usize,
    /// Total pixels across current pages, including borders.
    pub capacity_area: u128,
    /// Pixels held by allocations, including space awaiting reclamation.
    pub allocated_area: u128,
    /// Pixels in free allocator blocks, excluding unusable margins.
    pub free_area: u128,
    /// Number of free blocks across the current page allocators.
    pub free_blocks: usize,
    /// Estimated texture bytes for all active pages and channels, excluding CPU mirrors.
    pub estimated_gpu_bytes: u128,
}

/// Configuration for [`RuntimeAtlas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAtlasOptions {
    /// Initial size of newly created GPU texture pages.
    pub page_size: Extent,
    /// Optional upper bound enabling automatic in-place page growth (`ResizePage`) before
    /// spawning additional pages (e.g. CJK dynamic glyph atlas `512×512 -> 1024×1024 -> 2048×2048`).
    /// When `None`, pages stay fixed at `page_size` unless explicitly expanded via [`RuntimeAtlas::grow_page`].
    pub max_page_size: Option<Extent>,
    /// Per-page strategy, defaulting to bucketed shelves. Buddy tile sizes count alignment units.
    pub allocator: DynamicAllocatorKind,
    /// Pixel border, gap, extrusion and alignment around live entries.
    pub spacing: Spacing,
    /// Allows quarter turns by default. A channel that forbids rotation disables it for all entries.
    pub rotation: RotationPolicy,
    /// Primary channel format (used when `channels` is empty).
    pub format: PixelFormat,
    /// Primary channel color space (used when `channels` is empty).
    pub color_space: ColorSpace,
    /// Optional synchronized multi-channel specifications (e.g. Albedo + Normal + ORM).
    /// When empty, defaults to a single `"albedo"` channel derived from `format`, `color_space`, and `background`.
    pub channels: Vec<ChannelSpec>,
    /// Maximum active page count, unlimited by default.
    pub max_pages: Option<u32>,
    /// Keep optional CPU pixel backing mirrors per page/channel (disabled by default to save RAM).
    pub cpu_mirror: bool,
    /// Emit `AtlasUpdate::Clear` on evicted regions when reclaimed.
    pub clear_on_evict: bool,
    /// RGBA8 fill for the implicit channel, transparent black by default.
    pub background: [u8; 4],
    /// Byte ceiling for an individual pixel buffer, initially 512 MiB.
    pub max_buffer_bytes: usize,
}

impl Default for RuntimeAtlasOptions {
    fn default() -> Self {
        Self {
            page_size: Extent::new(1024, 1024).expect("1024x1024 is positive"),
            max_page_size: None,
            allocator: DynamicAllocatorKind::BucketedShelf,
            spacing: Spacing::default(),
            rotation: RotationPolicy::Allowed,
            format: PixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            channels: Vec::new(),
            max_pages: None,
            cpu_mirror: false,
            clear_on_evict: false,
            background: [0, 0, 0, 0],
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES,
        }
    }
}

impl RuntimeAtlasOptions {
    /// Ready-to-use preset for dynamic GPU glyph / CJK text atlases:
    /// single-channel `R8` linear coverage, upright `BucketedShelf` packing, 1px gap,
    /// zero extrude, and lazy in-place page growth from `initial_page_size` up to `max_page_size`.
    pub fn glyph_atlas(initial_page_size: Extent, max_page_size: Extent) -> Self {
        Self {
            page_size: initial_page_size,
            max_page_size: Some(max_page_size),
            allocator: DynamicAllocatorKind::BucketedShelf,
            spacing: Spacing {
                border: 0,
                gap: 1,
                extrude: 0,
                align: 1,
            },
            rotation: RotationPolicy::Disallowed,
            format: PixelFormat::R8,
            color_space: ColorSpace::Linear,
            channels: Vec::new(),
            max_pages: None,
            cpu_mirror: false,
            clear_on_evict: false,
            background: [0, 0, 0, 0],
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES,
        }
    }

    /// Synchronized multi-channel dynamic atlas preset (e.g. dynamic PBR decals or paper-doll
    /// character assembly sharing one allocator across Albedo + Normal + ORM textures).
    pub fn multi_channel(page_size: Extent, channels: Vec<ChannelSpec>) -> Self {
        let first = channels
            .first()
            .cloned()
            .unwrap_or_else(ChannelSpec::albedo);
        let allow_rot = if channels.iter().any(|c| c.semantic.forbids_rotation()) {
            RotationPolicy::Disallowed
        } else {
            RotationPolicy::Allowed
        };
        Self {
            page_size,
            format: first.format,
            color_space: first.semantic.color_space(),
            background: first.default_fill,
            rotation: allow_rot,
            channels,
            ..Self::default()
        }
    }
}

struct LivePage {
    handle: PageHandle,
    size: Extent,
    usable_grid: Extent,
    revision: u64,
    allocator: DynamicAllocator,
    /// Number of deferred evictions still referencing allocations on this page.
    deferred_refs: usize,
    /// Optional CPU backing mirrors, aligned 1:1 with `RuntimeAtlas::channels`.
    cpu_mirrors: Vec<PixelBuffer>,
}

struct EntrySlot {
    generation: u32,
    active: bool,
    page: PageHandle,
    token: AllocToken,
    content: Rect,
    allocation: Rect,
    orientation: Orientation,
    last_used_frame: u64,
    key: Option<Box<str>>,
}

struct DeferredFree {
    release_fence: u64,
    page: PageHandle,
    token: AllocToken,
    allocation: Rect,
}

struct RetiredPage {
    release_fence: u64,
    page: PageHandle,
}

/// Generational-handle dynamic GPU texture atlas with command-stream updates, in-place page
/// growth, synchronized multi-channel support, built-in LRU frame tracking, and compaction.
pub struct RuntimeAtlas {
    owner: u32,
    options: RuntimeAtlasOptions,
    channels: Vec<ChannelSpec>,
    channel_index_by_name: HashMap<String, usize>,
    origin_offset: u32,
    min_border: u32,
    content_offset: u32,
    allocation_extra: u32,
    align: u32,
    max_page_size: Extent,
    max_usable_grid: Extent,
    layout_revision: u64,
    current_frame: u64,
    pages: Vec<LivePage>,
    page_index_by_handle: HashMap<PageHandle, usize>,
    next_page_id: u32,
    entries: Vec<EntrySlot>,
    free_entries: Vec<u32>,
    key_to_handle: HashMap<Box<str>, Handle>,
    deferred_frees: Vec<DeferredFree>,
    retired_pages: Vec<RetiredPage>,
    updates: Vec<AtlasUpdate>,
    live_count: usize,
}

impl RuntimeAtlas {
    /// Creates an empty cache. Pages are created on demand. Drain the updates
    /// before drawing newly inserted entries.
    ///
    /// # Errors
    ///
    /// Rejects invalid channel definitions, unusable page geometry, growth limits
    /// below the initial size and unsupported allocator settings.
    ///
    /// # Examples
    ///
    /// ```
    /// use tex_packer_core::{Extent, PixelView};
    /// use tex_packer_core::runtime::{AtlasUpdate, RuntimeAtlas, RuntimeAtlasOptions};
    ///
    /// let options = RuntimeAtlasOptions::glyph_atlas(Extent::new(16, 16)?, Extent::new(32, 32)?);
    /// let mut cache = RuntimeAtlas::new(options)?;
    /// let glyph = cache.insert(PixelView::from_r8(2, 2, &[0, 255, 255, 0])?)?;
    /// let before = cache.resolve(glyph).unwrap();
    /// cache.grow_page(before.page, Extent::new(32, 32)?)?;
    /// let after = cache.resolve(glyph).unwrap();
    /// assert_eq!(before.content, after.content);
    /// assert_ne!(before.uv, after.uv);
    /// let commands = cache.drain_updates();
    /// assert!(matches!(commands.last(), Some(AtlasUpdate::ResizePage { .. })));
    /// # Ok::<(), tex_packer_core::TexPackerError>(())
    /// ```
    pub fn new(mut options: RuntimeAtlasOptions) -> Result<Self> {
        let channels = if options.channels.is_empty() {
            let semantic = match options.color_space {
                ColorSpace::Srgb => ChannelSemantic::ColorSrgb,
                ColorSpace::Linear => ChannelSemantic::LinearData,
            };
            vec![ChannelSpec {
                name: "albedo".into(),
                format: options.format,
                semantic,
                default_fill: options.background,
            }]
        } else {
            let mut seen = HashSet::with_capacity(options.channels.len());
            for ch in &options.channels {
                if ch.name.trim().is_empty() {
                    return Err(TexPackerError::InvalidChannel {
                        reason: "runtime channel name must not be empty".into(),
                    });
                }
                if !seen.insert(ch.name.as_str()) {
                    return Err(TexPackerError::InvalidChannel {
                        reason: format!("duplicate runtime channel '{}'", ch.name),
                    });
                }
                if matches!(ch.semantic, ChannelSemantic::TangentNormal { .. })
                    && matches!(ch.format, PixelFormat::R8 | PixelFormat::R16)
                {
                    return Err(TexPackerError::InvalidChannel {
                        reason: format!(
                            "runtime channel '{}' cannot use single-channel {:?} for TangentNormal",
                            ch.name, ch.format
                        ),
                    });
                }
            }
            // Synchronize primary convenience fields with channels[0].
            options.format = options.channels[0].format;
            options.color_space = options.channels[0].semantic.color_space();
            options.background = options.channels[0].default_fill;
            if options
                .channels
                .iter()
                .any(|c| c.semantic.forbids_rotation())
            {
                options.rotation = RotationPolicy::Disallowed;
            }
            options.channels.clone()
        };

        let channel_index_by_name: HashMap<String, usize> = channels
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.clone(), i))
            .collect();

        let align = options.spacing.align.max(1);
        let origin_offset =
            align_up(options.spacing.border, align).ok_or_else(|| TexPackerError::Runtime {
                reason: "border padding alignment overflows u32".into(),
            })?;
        let min_border = origin_offset
            .checked_add(options.spacing.border)
            .ok_or_else(|| TexPackerError::Runtime {
                reason: "border margin overflows u32".into(),
            })?;
        let usable_grid = compute_usable_grid(options.page_size, min_border, align)?;
        let max_page_size = match options.max_page_size {
            Some(max_sz) => {
                if max_sz.width() < options.page_size.width()
                    || max_sz.height() < options.page_size.height()
                {
                    return Err(TexPackerError::Runtime {
                        reason: format!(
                            "max_page_size ({}x{}) cannot be smaller than page_size ({}x{})",
                            max_sz.width(),
                            max_sz.height(),
                            options.page_size.width(),
                            options.page_size.height()
                        ),
                    });
                }
                max_sz
            }
            None => options.page_size,
        };
        let max_usable_grid = compute_usable_grid(max_page_size, min_border, align)?;
        let allocation_extra = options
            .spacing
            .extrude
            .checked_mul(2)
            .and_then(|v| v.checked_add(options.spacing.gap))
            .ok_or_else(|| TexPackerError::Runtime {
                reason: "spacing padding/extrusion overflows u32".into(),
            })?;
        let content_offset = options
            .spacing
            .extrude
            .checked_add(options.spacing.gap / 2)
            .ok_or_else(|| TexPackerError::Runtime {
                reason: "content offset overflows u32".into(),
            })?;
        // Validate allocator construction upfront (e.g. QuadtreeBuddy min_tile check).
        let _ = DynamicAllocator::new(options.allocator, usable_grid)?;

        Ok(Self {
            owner: allocate_atlas_id()?,
            options,
            channels,
            channel_index_by_name,
            origin_offset,
            min_border,
            content_offset,
            allocation_extra,
            align,
            max_page_size,
            max_usable_grid,
            layout_revision: 0,
            current_frame: 0,
            pages: Vec::new(),
            page_index_by_handle: HashMap::new(),
            next_page_id: 0,
            entries: Vec::new(),
            free_entries: Vec::new(),
            key_to_handle: HashMap::new(),
            deferred_frees: Vec::new(),
            retired_pages: Vec::new(),
            updates: Vec::new(),
            live_count: 0,
        })
    }

    /// Returns the synchronized channel specifications backing every runtime page.
    #[inline]
    pub fn channels(&self) -> &[ChannelSpec] {
        &self.channels
    }

    /// Advances the internal LRU frame clock (`frame` is monotonic).
    #[inline]
    pub fn begin_frame(&mut self, frame: u64) {
        self.current_frame = self.current_frame.max(frame);
    }

    /// Returns the current LRU frame clock.
    #[inline]
    pub const fn current_frame(&self) -> u64 {
        self.current_frame
    }

    /// Marks `handle` as used in the current frame (`current_frame`).
    #[inline]
    pub fn touch(&mut self, handle: Handle) -> bool {
        let frame = self.current_frame;
        self.touch_at(handle, frame)
    }

    /// Marks `handle` as used at `frame` (monotonic per entry).
    #[inline]
    pub fn touch_at(&mut self, handle: Handle, frame: u64) -> bool {
        if handle.owner != self.owner {
            return false;
        }
        let Some(entry) = self.entries.get_mut(handle.slot as usize) else {
            return false;
        };
        if !entry.active || entry.generation != handle.generation {
            return false;
        }
        entry.last_used_frame = entry.last_used_frame.max(frame);
        true
    }

    /// Returns the frame number when `handle` was last inserted or touched.
    #[inline]
    pub fn last_used_frame(&self, handle: Handle) -> Option<u64> {
        if handle.owner != self.owner {
            return None;
        }
        let entry = self.entries.get(handle.slot as usize)?;
        if !entry.active || entry.generation != handle.generation {
            return None;
        }
        Some(entry.last_used_frame)
    }

    /// Evicts up to `max_count` least-recently-used live entries that have been idle for at least
    /// `min_idle_frames` (`current_frame - last_used_frame >= min_idle_frames`), deferring GPU
    /// allocator reclamation until `advance_fence` reaches `release_fence`.
    pub fn evict_lru(
        &mut self,
        max_count: usize,
        min_idle_frames: u64,
        release_fence: u64,
    ) -> Vec<Handle> {
        let candidates = self.collect_lru_candidates(min_idle_frames);
        let mut evicted = Vec::with_capacity(max_count.min(candidates.len()));
        for (handle, _) in candidates.into_iter().take(max_count) {
            if self.evict(handle, release_fence) {
                evicted.push(handle);
            }
        }
        evicted
    }

    /// Immediate (non-fenced) variant of [`Self::evict_lru`], for callers that have already
    /// guaranteed GPU fences covering all `min_idle_frames`-old entries have completed.
    pub fn evict_lru_immediate(&mut self, max_count: usize, min_idle_frames: u64) -> Vec<Handle> {
        let candidates = self.collect_lru_candidates(min_idle_frames);
        let mut evicted = Vec::with_capacity(max_count.min(candidates.len()));
        for (handle, _) in candidates.into_iter().take(max_count) {
            if self.evict_immediate(handle) {
                evicted.push(handle);
            }
        }
        evicted
    }

    /// Evicts the coldest idle entries until at least `target_area` pixels of allocation area
    /// have been scheduled for release at `release_fence`.
    pub fn evict_lru_for_area(
        &mut self,
        target_area: u128,
        min_idle_frames: u64,
        release_fence: u64,
    ) -> Vec<Handle> {
        let candidates = self.collect_lru_candidates(min_idle_frames);
        let mut evicted = Vec::new();
        let mut freed = 0u128;
        for (handle, area) in candidates {
            if freed >= target_area {
                break;
            }
            if self.evict(handle, release_fence) {
                evicted.push(handle);
                freed = freed.saturating_add(area);
            }
        }
        evicted
    }

    fn collect_lru_candidates(&self, min_idle_frames: u64) -> Vec<(Handle, u128)> {
        let now = self.current_frame;
        let mut cands: Vec<(u64, u32, u32, u128)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                if !e.active {
                    return None;
                }
                if now.saturating_sub(e.last_used_frame) < min_idle_frames {
                    return None;
                }
                Some((
                    e.last_used_frame,
                    idx as u32,
                    e.generation,
                    e.allocation.area(),
                ))
            })
            .collect();
        cands.sort_unstable_by_key(|&(frame, slot, _, _)| (frame, slot));
        cands
            .into_iter()
            .map(|(_, slot, generation, area)| {
                (
                    Handle {
                        owner: self.owner,
                        slot,
                        generation,
                    },
                    area,
                )
            })
            .collect()
    }

    #[inline]
    fn rebuild_page_index(&mut self) {
        self.page_index_by_handle.clear();
        for (idx, p) in self.pages.iter().enumerate() {
            self.page_index_by_handle.insert(p.handle, idx);
        }
    }

    /// Returns the current pixel dimensions of `page`.
    pub fn page_size(&self, page: PageHandle) -> Option<Extent> {
        let &idx = self.page_index_by_handle.get(&page)?;
        Some(self.pages[idx].size)
    }

    /// Returns the monotonic revision of `page` (increments on every `ResizePage`).
    pub fn page_revision(&self, page: PageHandle) -> Option<u64> {
        let &idx = self.page_index_by_handle.get(&page)?;
        Some(self.pages[idx].revision)
    }

    /// Returns the atlas-wide monotonic revision (increments on `ResizePage` and `compact`).
    #[inline]
    pub const fn layout_revision(&self) -> u64 {
        self.layout_revision
    }

    /// Expands `page` in-place to `new_size` (`new_size.w >= old.w && new_size.h >= old.h`),
    /// emitting [`AtlasUpdate::ResizePage`] while preserving every existing [`Handle`] and
    /// pixel `Rect` at its exact original coordinates.
    pub fn grow_page(&mut self, page: PageHandle, new_size: Extent) -> Result<()> {
        let Some(&page_idx) = self.page_index_by_handle.get(&page) else {
            return Err(TexPackerError::Runtime {
                reason: format!("unknown runtime page {:?}", page),
            });
        };
        let old_size = self.pages[page_idx].size;
        if new_size.width() < old_size.width() || new_size.height() < old_size.height() {
            return Err(TexPackerError::Runtime {
                reason: format!(
                    "cannot shrink page {:?} from {}x{} to {}x{}",
                    page,
                    old_size.width(),
                    old_size.height(),
                    new_size.width(),
                    new_size.height()
                ),
            });
        }
        if let Some(limit) = self.options.max_page_size
            && (new_size.width() > limit.width() || new_size.height() > limit.height())
        {
            return Err(TexPackerError::Runtime {
                reason: format!(
                    "requested grow size {}x{} exceeds max_page_size {}x{}",
                    new_size.width(),
                    new_size.height(),
                    limit.width(),
                    limit.height()
                ),
            });
        }
        if new_size == old_size {
            return Ok(());
        }
        let new_usable_grid = compute_usable_grid(new_size, self.min_border, self.align)?;
        // Stage CPU mirror expansion across all channels before mutating allocator so OOM stays atomic.
        let staged_mirrors = if self.options.cpu_mirror {
            let mut next_mirrors = Vec::with_capacity(self.channels.len());
            for (ch_idx, ch) in self.channels.iter().enumerate() {
                let mut next = PixelBuffer::new_channel_filled(
                    new_size,
                    ch.format,
                    ch.semantic.color_space(),
                    ch.default_fill,
                    ch.semantic.normal_rotation().is_some(),
                    self.options.max_buffer_bytes,
                )?;
                if let Some(old_mirror) = self.pages[page_idx].cpu_mirrors.get(ch_idx) {
                    blit(
                        old_mirror.as_view(),
                        &mut next,
                        BlitParams {
                            src_rect: Rect::from_extent(0, 0, old_mirror.size()),
                            dst_x: 0,
                            dst_y: 0,
                            orientation: Orientation::Upright,
                            extrude: 0,
                            gutter_mode: GutterMode::Transparent,
                            normal_rotation: None,
                        },
                    )?;
                }
                next_mirrors.push(next);
            }
            next_mirrors
        } else {
            Vec::new()
        };

        self.pages[page_idx].allocator.grow(new_usable_grid)?;
        self.pages[page_idx].size = new_size;
        self.pages[page_idx].usable_grid = new_usable_grid;
        self.pages[page_idx].revision += 1;
        if self.options.cpu_mirror {
            self.pages[page_idx].cpu_mirrors = staged_mirrors;
        }
        self.layout_revision += 1;
        self.updates.push(AtlasUpdate::ResizePage {
            page,
            old_size,
            new_size,
            format: self.options.format,
            color_space: self.options.color_space,
            background: self.options.background,
            channel_count: self.channels.len(),
        });
        Ok(())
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
    ) -> Result<(PageHandle, Rect, PixelBuffer)> {
        if handle.owner != self.owner {
            return Err(TexPackerError::Runtime {
                reason: "handle does not belong to this RuntimeAtlas".into(),
            });
        }
        let ch_spec =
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
        let extrude = self.options.spacing.extrude;
        let patch_x = entry.content.x - extrude;
        let patch_y = entry.content.y - extrude;
        let patch_w = entry.content.w + extrude * 2;
        let patch_h = entry.content.h + extrude * 2;
        let mut patch = PixelBuffer::new_channel_filled(
            Extent::new(patch_w, patch_h)?,
            ch_spec.format,
            ch_spec.semantic.color_space(),
            ch_spec.default_fill,
            ch_spec.semantic.normal_rotation().is_some(),
            self.options.max_buffer_bytes,
        )?;
        blit(
            pixels,
            &mut patch,
            BlitParams {
                src_rect: Rect::from_extent(0, 0, pixels.size()),
                dst_x: extrude,
                dst_y: extrude,
                orientation: entry.orientation,
                extrude,
                gutter_mode: GutterMode::ClampEdge,
                normal_rotation: ch_spec.semantic.normal_rotation(),
            },
        )?;
        Ok((
            entry.page,
            Rect::new(patch_x, patch_y, patch_w, patch_h),
            patch,
        ))
    }

    /// Replaces one channel of a live entry and emits [`AtlasUpdate::Upload`].
    /// The patch uses the existing placement and the channel’s normal rotation policy.
    pub fn update_channel(
        &mut self,
        handle: Handle,
        channel_index: usize,
        pixels: PixelView<'_>,
    ) -> Result<()> {
        let (page_handle, dirty_rect, patch) =
            self.prepare_channel_patch(handle, channel_index, pixels)?;
        if let Some(&p_idx) = self.page_index_by_handle.get(&page_handle)
            && let Some(mirror) = self.pages[p_idx].cpu_mirrors.get_mut(channel_index)
        {
            let _ = blit(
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
        }
        self.updates.push(AtlasUpdate::Upload {
            page: page_handle,
            channel_index,
            rect: dirty_rect,
            pixels: patch,
        });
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
            let (page_handle, dirty_rect, patch) =
                self.prepare_channel_patch(handle, ch_idx, view)?;
            staged.push((ch_idx, page_handle, dirty_rect, patch));
        }
        for (ch_idx, page_handle, dirty_rect, patch) in staged {
            if let Some(&p_idx) = self.page_index_by_handle.get(&page_handle)
                && let Some(mirror) = self.pages[p_idx].cpu_mirrors.get_mut(ch_idx)
            {
                let _ = blit(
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
            }
            self.updates.push(AtlasUpdate::Upload {
                page: page_handle,
                channel_index: ch_idx,
                rect: dirty_rect,
                pixels: patch,
            });
        }
        Ok(())
    }

    /// Allocates space for a sprite of `size` without uploading pixel data.
    ///
    /// Note: GPU/mirror texels in the allocated region remain uninitialized (or retain previous
    /// evicted contents when `clear_on_evict == false`) until written via [`Self::update_channel`]
    /// or [`Self::update_channels`].
    pub fn allocate(&mut self, size: Extent) -> Result<Handle> {
        self.allocate_internal(size, None, &[])
    }

    /// Allocates space and emits an [`AtlasUpdate::Upload`] command for `pixels` on channel 0
    /// (plus updates the optional CPU mirror).
    pub fn insert(&mut self, pixels: PixelView<'_>) -> Result<Handle> {
        self.allocate_internal(pixels.size(), None, &[(0, pixels)])
    }

    /// Keyed variant of [`Self::insert`] enforcing unique live keys.
    pub fn insert_keyed(
        &mut self,
        key: impl Into<String>,
        pixels: PixelView<'_>,
    ) -> Result<Handle> {
        let key: Box<str> = key.into().into_boxed_str();
        if self.key_to_handle.contains_key(&key) {
            return Err(TexPackerError::DuplicateKey {
                key: key.into_string(),
            });
        }
        self.allocate_internal(pixels.size(), Some(key), &[(0, pixels)])
    }

    /// Allocates one synchronized slot across all configured channels and uploads every supplied
    /// named channel (all provided views must share identical dimensions; omitted optional
    /// secondary channels remain at their channel `default_fill`).
    pub fn insert_channels(
        &mut self,
        key: Option<String>,
        channels: &[(&str, PixelView<'_>)],
    ) -> Result<Handle> {
        if channels.is_empty() {
            return Err(TexPackerError::InvalidChannel {
                reason: "insert_channels requires at least one channel pixel view".into(),
            });
        }
        let key_box = key.map(String::into_boxed_str);
        if let Some(ref k) = key_box
            && self.key_to_handle.contains_key(k)
        {
            return Err(TexPackerError::DuplicateKey { key: k.to_string() });
        }
        let expected_size = channels[0].1.size();
        let mut seen = HashSet::with_capacity(channels.len());
        let mut indexed = Vec::with_capacity(channels.len());
        for &(name, view) in channels {
            let &ch_idx = self.channel_index_by_name.get(name).ok_or_else(|| {
                TexPackerError::InvalidChannel {
                    reason: format!("unknown runtime channel '{name}'"),
                }
            })?;
            if !seen.insert(ch_idx) {
                return Err(TexPackerError::InvalidChannel {
                    reason: format!("duplicate channel '{name}' in insert_channels"),
                });
            }
            if view.size() != expected_size {
                return Err(TexPackerError::InvalidChannel {
                    reason: format!(
                        "runtime channel '{name}' size {}x{} does not match primary {}x{}",
                        view.width(),
                        view.height(),
                        expected_size.width(),
                        expected_size.height()
                    ),
                });
            }
            indexed.push((ch_idx, view));
        }
        self.allocate_internal(expected_size, key_box, &indexed)
    }

    /// O(1), zero-allocation lookup of a live entry by generational handle.
    #[inline]
    pub fn resolve(&self, handle: Handle) -> Option<LiveRegion> {
        if handle.owner != self.owner {
            return None;
        }
        let entry = self.entries.get(handle.slot as usize)?;
        if !entry.active || entry.generation != handle.generation {
            return None;
        }
        let &page_idx = self.page_index_by_handle.get(&entry.page)?;
        let live_page = &self.pages[page_idx];
        let pw = live_page.size.width() as f32;
        let ph = live_page.size.height() as f32;
        let c = entry.content;
        Some(LiveRegion {
            page: entry.page,
            page_size: live_page.size,
            page_revision: live_page.revision,
            content: c,
            allocation: entry.allocation,
            orientation: entry.orientation,
            uv: [
                c.x as f32 / pw,
                c.y as f32 / ph,
                (c.x + c.w) as f32 / pw,
                (c.y + c.h) as f32 / ph,
            ],
        })
    }

    /// Looks up the current [`Handle`] for a keyed entry.
    pub fn handle_for_key(&self, key: &str) -> Option<Handle> {
        self.key_to_handle.get(key).copied()
    }

    /// Evicts `handle` immediately (equivalent to `evict(handle, 0)` + `advance_fence(0)`).
    pub fn evict_immediate(&mut self, handle: Handle) -> bool {
        self.evict_with_fence(handle, None)
    }

    /// Evicts `handle` logically right away (invalidating the handle immediately so stale
    /// lookups fail), while deferring physical allocator reuse until `advance_fence(completed)`
    /// reaches `release_fence` (preventing GPU in-flight frame hazards).
    pub fn evict(&mut self, handle: Handle, release_fence: u64) -> bool {
        self.evict_with_fence(handle, Some(release_fence))
    }

    /// Evicts a keyed entry immediately.
    pub fn evict_by_key(&mut self, key: &str) -> bool {
        let Some(handle) = self.key_to_handle.get(key).copied() else {
            return false;
        };
        self.evict_immediate(handle)
    }

    /// Releases all deferred evictions whose `release_fence <= completed_fence` back to their
    /// underlying allocators and destroys any newly emptied trailing pages.
    pub fn advance_fence(&mut self, completed_fence: u64) -> usize {
        let mut reclaimed = 0usize;
        let mut i = 0;
        while i < self.deferred_frees.len() {
            if self.deferred_frees[i].release_fence <= completed_fence {
                let item = self.deferred_frees.swap_remove(i);
                self.reclaim_allocation(item.page, item.token, item.allocation, true);
                reclaimed += 1;
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < self.retired_pages.len() {
            if self.retired_pages[i].release_fence <= completed_fence {
                let retired = self.retired_pages.swap_remove(i);
                self.updates
                    .push(AtlasUpdate::DestroyPage { page: retired.page });
            } else {
                i += 1;
            }
        }
        self.prune_empty_pages();
        reclaimed
    }

    /// Repacks all live entries tightly into fresh clean pages, emitting GPU `CreatePage` ->
    /// `Copy` -> `DestroyPage` commands while keeping every existing [`Handle`] valid!
    ///
    /// Returns zero without changing the atlas if the proposed layout needs more live pages.
    ///
    /// Guarantees:
    /// - Atomic rollback: builds compacted pages, entry updates, and command streams in temporary
    ///   storage and commits ONLY after all live entries succeed within `options.max_pages`.
    /// - GPU fence safety: if deferred evictions are still pending, old pages are retired behind
    ///   the maximum pending fence and destroyed only once `advance_fence` reaches it.
    pub fn compact(&mut self) -> Result<usize> {
        let live_slots: Vec<u32> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.active.then_some(i as u32))
            .collect();
        if live_slots.is_empty() {
            return Ok(0);
        }

        let layout_items: Vec<LayoutItem> = live_slots
            .iter()
            .map(|&slot| {
                let e = &self.entries[slot as usize];
                LayoutItem::new(slot, e.content.w, e.content.h)
                    .expect("live content is positive")
                    .with_rotation(false)
            })
            .collect();

        // Choose target compaction page size from actual live entry needs (and initial page size),
        // without artificially combining orthogonal dimensions from mismatched manually grown pages.
        let old_total_area: u128 = self.pages.iter().map(|p| p.size.area()).sum();
        let mut min_req_w = self.options.page_size.width();
        let mut min_req_h = self.options.page_size.height();
        for &slot in &live_slots {
            let e = &self.entries[slot as usize];
            let need_w = self
                .origin_offset
                .saturating_add(e.allocation.w)
                .saturating_add(self.options.spacing.border);
            let need_h = self
                .origin_offset
                .saturating_add(e.allocation.h)
                .saturating_add(self.options.spacing.border);
            min_req_w = min_req_w.max(need_w);
            min_req_h = min_req_h.max(need_h);
        }
        let compact_page_size = Extent::new(min_req_w, min_req_h)?;
        let compact_usable_grid =
            compute_usable_grid(compact_page_size, self.min_border, self.align)?;

        let layout_opts = LayoutOptions {
            page: PageConstraint::fixed_size(compact_page_size),
            spacing: self.options.spacing,
            rotation: RotationPolicy::Disallowed,
            search: Search::Fast,
            max_pages: self.options.max_pages,
            ..Default::default()
        };
        let plan = tex_packer_layout::pack(&layout_items, &layout_opts)?;
        // Never allow compaction to inflate total GPU texture area or page count.
        if plan.pages().len() > self.pages.len()
            || (plan.pages().len() as u128).saturating_mul(compact_page_size.area())
                > old_total_area
        {
            return Ok(0);
        }

        // Stage everything in temporary buffers so any failure (e.g. `max_pages` overflow or
        // buffer limit) leaves `self` 100% unchanged!
        let mut staged_next_page_id = self.next_page_id;
        let mut staged_updates: Vec<AtlasUpdate> = Vec::new();
        let mut new_pages: Vec<LivePage> = Vec::with_capacity(plan.pages().len());

        let alloc_fresh_page = |next_id: &mut u32,
                                pages_vec: &mut Vec<LivePage>,
                                updates_vec: &mut Vec<AtlasUpdate>|
         -> Result<usize> {
            if let Some(limit) = self.options.max_pages
                && pages_vec.len() >= limit as usize
            {
                return Err(TexPackerError::Runtime {
                    reason: format!("compaction exceeded runtime max_pages={limit}"),
                });
            }
            let page_handle = PageHandle(*next_id);
            *next_id = next_id
                .checked_add(1)
                .ok_or_else(|| TexPackerError::Runtime {
                    reason: "runtime page handle space exhausted".into(),
                })?;
            let allocator = DynamicAllocator::new(self.options.allocator, compact_usable_grid)?;
            let cpu_mirrors = if self.options.cpu_mirror {
                let mut mirrors = Vec::with_capacity(self.channels.len());
                for ch in &self.channels {
                    mirrors.push(PixelBuffer::new_channel_filled(
                        compact_page_size,
                        ch.format,
                        ch.semantic.color_space(),
                        ch.default_fill,
                        ch.semantic.normal_rotation().is_some(),
                        self.options.max_buffer_bytes,
                    )?);
                }
                mirrors
            } else {
                Vec::new()
            };
            updates_vec.push(AtlasUpdate::CreatePage {
                page: page_handle,
                size: compact_page_size,
                format: self.options.format,
                color_space: self.options.color_space,
                background: self.options.background,
                channel_count: self.channels.len(),
            });
            let idx = pages_vec.len();
            pages_vec.push(LivePage {
                handle: page_handle,
                size: compact_page_size,
                usable_grid: compact_usable_grid,
                revision: 0,
                allocator,
                deferred_refs: 0,
                cpu_mirrors,
            });
            Ok(idx)
        };

        for _ in plan.pages() {
            alloc_fresh_page(
                &mut staged_next_page_id,
                &mut new_pages,
                &mut staged_updates,
            )?;
        }

        let old_page_map: HashMap<PageHandle, usize> = self
            .pages
            .iter()
            .enumerate()
            .map(|(idx, p)| (p.handle, idx))
            .collect();

        struct RelocatedSlot {
            slot: usize,
            dst_page: PageHandle,
            token: AllocToken,
            allocation: Rect,
            content: Rect,
        }
        let mut staged_relocations: Vec<RelocatedSlot> = Vec::with_capacity(live_slots.len());

        for p in plan.placements() {
            let slot = p.item_id as usize;
            let entry = &self.entries[slot];
            let req_grid = self.reserve_grid(Extent::new(entry.content.w, entry.content.h)?)?;

            let mut placed = None;
            for (idx, page) in new_pages.iter_mut().enumerate() {
                if let Some(alloc) = page.allocator.allocate(req_grid, false) {
                    placed = Some((idx, page.handle, alloc));
                    break;
                }
            }
            let (dst_idx, dst_page, alloc) = match placed {
                Some(v) => v,
                None => {
                    let idx = alloc_fresh_page(
                        &mut staged_next_page_id,
                        &mut new_pages,
                        &mut staged_updates,
                    )?;
                    let alloc = new_pages[idx]
                        .allocator
                        .allocate(req_grid, false)
                        .ok_or_else(|| TexPackerError::Runtime {
                            reason: "compaction failed to allocate on fresh page".into(),
                        })?;
                    (idx, new_pages[idx].handle, alloc)
                }
            };

            let (dst_alloc_px, dst_content_px) = self.materialize_rect(
                alloc.rect,
                Extent::new(entry.content.w, entry.content.h)?,
                Orientation::Upright,
                compact_page_size,
            )?;

            let src_page = entry.page;
            let extrude = self.options.spacing.extrude;
            let copy_src = Rect::new(
                entry.content.x - extrude,
                entry.content.y - extrude,
                entry.content.w + extrude * 2,
                entry.content.h + extrude * 2,
            );
            let copy_dst = Rect::new(
                dst_content_px.x - extrude,
                dst_content_px.y - extrude,
                copy_src.w,
                copy_src.h,
            );

            staged_updates.push(AtlasUpdate::Copy {
                src_page,
                src_rect: copy_src,
                dst_page,
                dst_rect: copy_dst,
            });

            if self.options.cpu_mirror
                && let Some(&old_idx) = old_page_map.get(&src_page)
            {
                for (ch_idx, src_buf) in self.pages[old_idx].cpu_mirrors.iter().enumerate() {
                    if let Some(dst_buf) = new_pages[dst_idx].cpu_mirrors.get_mut(ch_idx) {
                        blit(
                            src_buf.as_view(),
                            dst_buf,
                            BlitParams {
                                src_rect: copy_src,
                                dst_x: copy_dst.x,
                                dst_y: copy_dst.y,
                                orientation: Orientation::Upright,
                                extrude: 0,
                                gutter_mode: GutterMode::Transparent,
                                normal_rotation: None,
                            },
                        )?;
                    }
                }
            }

            staged_relocations.push(RelocatedSlot {
                slot,
                dst_page,
                token: alloc.token,
                allocation: dst_alloc_px,
                content: dst_content_px,
            });
        }

        // The dynamic allocator may need more pages than the offline plan predicted; reject any
        // compaction that increases page count or total GPU texture capacity.
        if new_pages.len() > self.pages.len()
            || (new_pages.len() as u128).saturating_mul(compact_page_size.area()) > old_total_area
        {
            return Ok(0);
        }
        // All allocations & copies succeeded — commit atomically!
        let relocated = staged_relocations.len();
        for rel in staged_relocations {
            let entry = &mut self.entries[rel.slot];
            entry.page = rel.dst_page;
            entry.token = rel.token;
            entry.allocation = rel.allocation;
            entry.content = rel.content;
        }
        self.next_page_id = staged_next_page_id;
        self.layout_revision += 1;
        self.updates.extend(staged_updates);

        // Retire old pages safely: if any deferred evictions remain in flight on a page,
        // wait until that page's max pending fence completes before emitting `DestroyPage`!
        let mut page_max_fence: HashMap<PageHandle, u64> = HashMap::new();
        for df in self.deferred_frees.drain(..) {
            page_max_fence
                .entry(df.page)
                .and_modify(|f| *f = (*f).max(df.release_fence))
                .or_insert(df.release_fence);
        }
        let old_pages = core::mem::replace(&mut self.pages, new_pages);
        self.rebuild_page_index();
        for old in old_pages {
            if let Some(&fence) = page_max_fence.get(&old.handle) {
                self.retired_pages.push(RetiredPage {
                    release_fence: fence,
                    page: old.handle,
                });
            } else {
                self.updates
                    .push(AtlasUpdate::DestroyPage { page: old.handle });
            }
        }
        Ok(relocated)
    }

    /// Drains all queued GPU [`AtlasUpdate`] commands in exact execution order.
    pub fn drain_updates(&mut self) -> Vec<AtlasUpdate> {
        core::mem::take(&mut self.updates)
    }

    /// Reads the optional CPU pixel mirror for channel 0 of `page` (only populated when `cpu_mirror: true`).
    pub fn page_pixels(&self, page: PageHandle) -> Option<&PixelBuffer> {
        self.page_channel_pixels(page, 0)
    }

    /// Reads the optional CPU pixel mirror for a specific `channel_index` of `page`.
    pub fn page_channel_pixels(
        &self,
        page: PageHandle,
        channel_index: usize,
    ) -> Option<&PixelBuffer> {
        let &idx = self.page_index_by_handle.get(&page)?;
        self.pages[idx].cpu_mirrors.get(channel_index)
    }

    /// Sums current page capacity, allocation counts and estimated texture storage.
    pub fn stats(&self) -> RuntimeStats {
        let mut capacity_area = 0u128;
        let mut allocated_area = 0u128;
        let mut free_area = 0u128;
        let mut free_blocks = 0usize;
        let scale = self.align as u128 * self.align as u128;
        let total_bpp: u128 = self
            .channels
            .iter()
            .map(|c| c.format.bytes_per_pixel() as u128)
            .sum();

        for page in &self.pages {
            let st = page.allocator.stats();
            capacity_area += page.size.area();
            allocated_area += st.allocated_area * scale;
            free_area += st.free_area * scale;
            free_blocks += st.free_blocks;
        }

        RuntimeStats {
            num_pages: self.pages.len(),
            live_entries: self.live_count,
            deferred_evictions: self.deferred_frees.len(),
            capacity_area,
            allocated_area,
            free_area,
            free_blocks,
            estimated_gpu_bytes: capacity_area * total_bpp,
        }
    }

    fn allocate_internal(
        &mut self,
        content_size: Extent,
        key: Option<Box<str>>,
        channel_pixels: &[(usize, PixelView<'_>)],
    ) -> Result<Handle> {
        if self.free_entries.is_empty() && u32::try_from(self.entries.len()).is_err() {
            return Err(TexPackerError::Runtime {
                reason: "runtime atlas slot space exhausted".into(),
            });
        }
        let allow_rot = matches!(self.options.rotation, RotationPolicy::Allowed);
        let req_grid = self.reserve_grid(content_size)?;

        let fits_grid = |grid: Extent| -> bool {
            (req_grid.width() <= grid.width() && req_grid.height() <= grid.height())
                || (allow_rot
                    && req_grid.height() <= grid.width()
                    && req_grid.width() <= grid.height())
        };
        let fits_any =
            fits_grid(self.max_usable_grid) || self.pages.iter().any(|p| fits_grid(p.usable_grid));
        if !fits_any {
            return Err(TexPackerError::Runtime {
                reason: format!(
                    "texture {}x{} exceeds runtime page usable space",
                    content_size.width(),
                    content_size.height()
                ),
            });
        }

        // Pre-validate upload patch size ceiling BEFORE touching any allocator or page.
        let extrude = self.options.spacing.extrude;
        if !channel_pixels.is_empty() {
            let pw = content_size.width().checked_add(extrude.saturating_mul(2));
            let ph = content_size.height().checked_add(extrude.saturating_mul(2));
            let (Some(pw), Some(ph)) = (pw, ph) else {
                return Err(TexPackerError::Runtime {
                    reason: "upload patch dimensions overflow u32".into(),
                });
            };
            for &(ch_idx, _) in channel_pixels {
                let bpp = self.channels[ch_idx].format.bytes_per_pixel() as u128;
                let req_bytes = pw as u128 * ph as u128 * bpp;
                if req_bytes > self.options.max_buffer_bytes as u128 {
                    return Err(TexPackerError::AllocationLimitExceeded {
                        requested: req_bytes,
                        limit: self.options.max_buffer_bytes,
                    });
                }
            }
        }

        enum StagedPlacement {
            Existing {
                page_idx: usize,
                page_handle: PageHandle,
                page_size: Extent,
                alloc: tex_packer_layout::DynamicAlloc,
            },
            GrowExisting {
                page_idx: usize,
                page_handle: PageHandle,
                old_size: Extent,
                new_size: Extent,
                new_grid: Extent,
                next_allocator: DynamicAllocator,
                next_mirrors: Vec<PixelBuffer>,
                alloc: tex_packer_layout::DynamicAlloc,
            },
            CreateFresh {
                page_handle: PageHandle,
                next_page_id: u32,
                size: Extent,
                grid: Extent,
                allocator: DynamicAllocator,
                mirrors: Vec<PixelBuffer>,
                alloc: tex_packer_layout::DynamicAlloc,
            },
        }

        // 1. Try existing pages without resizing first.
        let mut staged: Option<StagedPlacement> = None;
        for (idx, page) in self.pages.iter_mut().enumerate() {
            if let Some(alloc) = page.allocator.allocate(req_grid, allow_rot) {
                staged = Some(StagedPlacement::Existing {
                    page_idx: idx,
                    page_handle: page.handle,
                    page_size: page.size,
                    alloc,
                });
                break;
            }
        }

        // 2. If auto-growth is configured (`max_page_size`), stage in-place growth on an existing
        //    page without mutating `self` until every fallible step (mirrors + upload patches) succeeds.
        if staged.is_none() && self.options.max_page_size.is_some() {
            let max_ch_bpp: u128 = self
                .channels
                .iter()
                .map(|c| c.format.bytes_per_pixel() as u128)
                .max()
                .unwrap_or(4);
            'find_grow: for (idx, page) in self.pages.iter().enumerate() {
                if page.size == self.max_page_size {
                    continue;
                }
                let mut cand_size = page.size;
                while cand_size != self.max_page_size {
                    cand_size = step_grow_extent(cand_size, self.max_page_size);
                    if self.options.cpu_mirror
                        && cand_size.area() * max_ch_bpp > self.options.max_buffer_bytes as u128
                    {
                        break;
                    }
                    let Ok(cand_grid) = compute_usable_grid(cand_size, self.min_border, self.align)
                    else {
                        break;
                    };
                    let mut trial = page.allocator.clone();
                    if trial.grow(cand_grid).is_ok()
                        && let Some(alloc) = trial.allocate(req_grid, allow_rot)
                    {
                        let next_mirrors = if self.options.cpu_mirror {
                            let mut mirrors = Vec::with_capacity(self.channels.len());
                            for (ch_idx, ch) in self.channels.iter().enumerate() {
                                let mut next = PixelBuffer::new_channel_filled(
                                    cand_size,
                                    ch.format,
                                    ch.semantic.color_space(),
                                    ch.default_fill,
                                    ch.semantic.normal_rotation().is_some(),
                                    self.options.max_buffer_bytes,
                                )?;
                                if let Some(old_mirror) = page.cpu_mirrors.get(ch_idx) {
                                    blit(
                                        old_mirror.as_view(),
                                        &mut next,
                                        BlitParams {
                                            src_rect: Rect::from_extent(0, 0, old_mirror.size()),
                                            dst_x: 0,
                                            dst_y: 0,
                                            orientation: Orientation::Upright,
                                            extrude: 0,
                                            gutter_mode: GutterMode::Transparent,
                                            normal_rotation: None,
                                        },
                                    )?;
                                }
                                mirrors.push(next);
                            }
                            mirrors
                        } else {
                            Vec::new()
                        };
                        staged = Some(StagedPlacement::GrowExisting {
                            page_idx: idx,
                            page_handle: page.handle,
                            old_size: page.size,
                            new_size: cand_size,
                            new_grid: cand_grid,
                            next_allocator: trial,
                            next_mirrors,
                            alloc,
                        });
                        break 'find_grow;
                    }
                }
            }
        }

        // 3. Otherwise stage a fresh page (strictly capped at `self.max_page_size`).
        let staged = match staged {
            Some(s) => s,
            None => {
                if let Some(limit) = self.options.max_pages
                    && self.pages.len() >= limit as usize
                {
                    return Err(TexPackerError::Runtime {
                        reason: format!("runtime max_pages={limit} reached"),
                    });
                }
                let page_handle = PageHandle(self.next_page_id);
                let next_id =
                    self.next_page_id
                        .checked_add(1)
                        .ok_or_else(|| TexPackerError::Runtime {
                            reason: "runtime page handle space exhausted".into(),
                        })?;

                let mut fresh_size = self.options.page_size;
                let mut found_fresh = None;
                loop {
                    let fresh_grid = compute_usable_grid(fresh_size, self.min_border, self.align)?;
                    if let Ok(mut allocator) =
                        DynamicAllocator::new(self.options.allocator, fresh_grid)
                        && let Some(alloc) = allocator.allocate(req_grid, allow_rot)
                    {
                        found_fresh = Some((fresh_size, fresh_grid, allocator, alloc));
                        break;
                    }
                    if fresh_size == self.max_page_size {
                        break;
                    }
                    fresh_size = step_grow_extent(fresh_size, self.max_page_size);
                }

                let (fresh_size, fresh_grid, allocator, alloc) =
                    found_fresh.ok_or_else(|| TexPackerError::Runtime {
                        reason: "failed to allocate on brand new runtime page".into(),
                    })?;
                let mirrors = if self.options.cpu_mirror {
                    let mut out = Vec::with_capacity(self.channels.len());
                    for ch in &self.channels {
                        out.push(PixelBuffer::new_channel_filled(
                            fresh_size,
                            ch.format,
                            ch.semantic.color_space(),
                            ch.default_fill,
                            ch.semantic.normal_rotation().is_some(),
                            self.options.max_buffer_bytes,
                        )?);
                    }
                    out
                } else {
                    Vec::new()
                };
                StagedPlacement::CreateFresh {
                    page_handle,
                    next_page_id: next_id,
                    size: fresh_size,
                    grid: fresh_grid,
                    allocator,
                    mirrors,
                    alloc,
                }
            }
        };

        let (dyn_alloc, target_page_size, page_handle) = match &staged {
            StagedPlacement::Existing {
                page_handle,
                page_size,
                alloc,
                ..
            } => (*alloc, *page_size, *page_handle),
            StagedPlacement::GrowExisting {
                page_handle,
                new_size,
                alloc,
                ..
            } => (*alloc, *new_size, *page_handle),
            StagedPlacement::CreateFresh {
                page_handle,
                size,
                alloc,
                ..
            } => (*alloc, *size, *page_handle),
        };

        let rollback_existing = |atlas: &mut Self, staged_ref: &StagedPlacement| {
            if let StagedPlacement::Existing {
                page_idx, alloc, ..
            } = staged_ref
            {
                atlas.pages[*page_idx].allocator.deallocate(alloc.token);
            }
        };

        let (allocation, content) = match self.materialize_rect(
            dyn_alloc.rect,
            content_size,
            dyn_alloc.orientation,
            target_page_size,
        ) {
            Ok(v) => v,
            Err(e) => {
                rollback_existing(self, &staged);
                return Err(e);
            }
        };

        // Stage ALL channel upload patches AND omitted-channel clears BEFORE committing any page
        // growth, creation, revision bump, or updates!
        let mut staged_uploads: Vec<(usize, Rect, PixelBuffer)> =
            Vec::with_capacity(channel_pixels.len());
        let mut staged_omitted_clears: Vec<(usize, Rect, [u8; 4], bool)> = Vec::new();
        if !channel_pixels.is_empty() {
            let patch_x = content.x - extrude;
            let patch_y = content.y - extrude;
            let patch_w = content.w + extrude * 2;
            let patch_h = content.h + extrude * 2;
            let dirty_rect = Rect::new(patch_x, patch_y, patch_w, patch_h);
            let patch_extent = match Extent::new(patch_w, patch_h) {
                Ok(e) => e,
                Err(e) => {
                    rollback_existing(self, &staged);
                    return Err(e.into());
                }
            };
            let mut provided = vec![false; self.channels.len()];
            for &(ch_idx, view) in channel_pixels {
                provided[ch_idx] = true;
                let ch_spec = &self.channels[ch_idx];
                let mut patch = match PixelBuffer::new_channel_filled(
                    patch_extent,
                    ch_spec.format,
                    ch_spec.semantic.color_space(),
                    ch_spec.default_fill,
                    ch_spec.semantic.normal_rotation().is_some(),
                    self.options.max_buffer_bytes,
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        rollback_existing(self, &staged);
                        return Err(e);
                    }
                };
                if let Err(e) = blit(
                    view,
                    &mut patch,
                    BlitParams {
                        src_rect: Rect::from_extent(0, 0, view.size()),
                        dst_x: extrude,
                        dst_y: extrude,
                        orientation: dyn_alloc.orientation,
                        extrude,
                        gutter_mode: GutterMode::ClampEdge,
                        normal_rotation: ch_spec.semantic.normal_rotation(),
                    },
                ) {
                    rollback_existing(self, &staged);
                    return Err(e);
                }
                staged_uploads.push((ch_idx, dirty_rect, patch));
            }
            // Reset every omitted channel in the reused/existing region back to `default_fill`
            // so stale pixels from an earlier evicted entry can never bleed into the new sprite.
            if !matches!(staged, StagedPlacement::CreateFresh { .. }) {
                for (ch_idx, was_provided) in provided.into_iter().enumerate() {
                    if !was_provided {
                        let ch_spec = &self.channels[ch_idx];
                        staged_omitted_clears.push((
                            ch_idx,
                            dirty_rect,
                            ch_spec.default_fill,
                            ch_spec.semantic.normal_rotation().is_some(),
                        ));
                    }
                }
            }
        }

        // Infallible atomic commit phase:
        let page_idx = match staged {
            StagedPlacement::Existing { page_idx, .. } => page_idx,
            StagedPlacement::GrowExisting {
                page_idx,
                page_handle,
                old_size,
                new_size,
                new_grid,
                next_allocator,
                next_mirrors,
                ..
            } => {
                let page = &mut self.pages[page_idx];
                page.allocator = next_allocator;
                page.size = new_size;
                page.usable_grid = new_grid;
                page.revision += 1;
                if self.options.cpu_mirror {
                    page.cpu_mirrors = next_mirrors;
                }
                self.layout_revision += 1;
                self.updates.push(AtlasUpdate::ResizePage {
                    page: page_handle,
                    old_size,
                    new_size,
                    format: self.options.format,
                    color_space: self.options.color_space,
                    background: self.options.background,
                    channel_count: self.channels.len(),
                });
                page_idx
            }
            StagedPlacement::CreateFresh {
                page_handle,
                next_page_id,
                size,
                grid,
                allocator,
                mirrors,
                ..
            } => {
                self.next_page_id = next_page_id;
                let idx = self.pages.len();
                self.pages.push(LivePage {
                    handle: page_handle,
                    size,
                    usable_grid: grid,
                    revision: 0,
                    allocator,
                    deferred_refs: 0,
                    cpu_mirrors: mirrors,
                });
                self.page_index_by_handle.insert(page_handle, idx);
                self.updates.push(AtlasUpdate::CreatePage {
                    page: page_handle,
                    size,
                    format: self.options.format,
                    color_space: self.options.color_space,
                    background: self.options.background,
                    channel_count: self.channels.len(),
                });
                idx
            }
        };

        for (ch_idx, dirty_rect, patch) in staged_uploads {
            if let Some(mirror) = self.pages[page_idx].cpu_mirrors.get_mut(ch_idx) {
                let _ = blit(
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
            }
            self.updates.push(AtlasUpdate::Upload {
                page: page_handle,
                channel_index: ch_idx,
                rect: dirty_rect,
                pixels: patch,
            });
        }
        for (ch_idx, dirty_rect, fill, is_normal) in staged_omitted_clears {
            if let Some(mirror) = self.pages[page_idx].cpu_mirrors.get_mut(ch_idx) {
                mirror.fill_rect_semantic(dirty_rect, fill, is_normal);
            }
            self.updates.push(AtlasUpdate::Clear {
                page: page_handle,
                channel_index: ch_idx,
                rect: dirty_rect,
                color: fill,
            });
        }

        let now = self.current_frame;
        let handle = if let Some(slot_idx) = self.free_entries.pop() {
            let slot = &mut self.entries[slot_idx as usize];
            slot.active = true;
            slot.page = page_handle;
            slot.token = dyn_alloc.token;
            slot.content = content;
            slot.allocation = allocation;
            slot.orientation = dyn_alloc.orientation;
            slot.last_used_frame = now;
            slot.key = key.clone();
            Handle {
                owner: self.owner,
                slot: slot_idx,
                generation: slot.generation,
            }
        } else {
            let slot_idx = self.entries.len() as u32;
            self.entries.push(EntrySlot {
                generation: 1,
                active: true,
                page: page_handle,
                token: dyn_alloc.token,
                content,
                allocation,
                orientation: dyn_alloc.orientation,
                last_used_frame: now,
                key: key.clone(),
            });
            Handle {
                owner: self.owner,
                slot: slot_idx,
                generation: 1,
            }
        };

        if let Some(k) = key {
            self.key_to_handle.insert(k, handle);
        }
        self.live_count += 1;
        Ok(handle)
    }

    fn evict_with_fence(&mut self, handle: Handle, release_fence: Option<u64>) -> bool {
        if handle.owner != self.owner {
            return false;
        }
        let Some(slot) = self.entries.get_mut(handle.slot as usize) else {
            return false;
        };
        if !slot.active || slot.generation != handle.generation {
            return false;
        }
        let (page, token, allocation, key) =
            (slot.page, slot.token, slot.allocation, slot.key.take());
        slot.active = false;
        // Retire a slot permanently rather than reissue its first generation.
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            self.free_entries.push(handle.slot);
        }
        self.live_count -= 1;

        if let Some(k) = key {
            self.key_to_handle.remove(&k);
        }

        if let Some(fence) = release_fence {
            if let Some(&p_idx) = self.page_index_by_handle.get(&page) {
                self.pages[p_idx].deferred_refs += 1;
            }
            self.deferred_frees.push(DeferredFree {
                release_fence: fence,
                page,
                token,
                allocation,
            });
        } else {
            self.reclaim_allocation(page, token, allocation, false);
            self.prune_empty_pages();
        }
        true
    }

    fn reclaim_allocation(
        &mut self,
        page: PageHandle,
        token: AllocToken,
        allocation: Rect,
        from_deferred: bool,
    ) {
        if let Some(&p_idx) = self.page_index_by_handle.get(&page) {
            let live_page = &mut self.pages[p_idx];
            if from_deferred {
                live_page.deferred_refs = live_page.deferred_refs.saturating_sub(1);
            }
            live_page.allocator.deallocate(token);
            if self.options.clear_on_evict {
                for (ch_idx, ch) in self.channels.iter().enumerate() {
                    if let Some(mirror) = live_page.cpu_mirrors.get_mut(ch_idx) {
                        mirror.fill_rect_semantic(
                            allocation,
                            ch.default_fill,
                            ch.semantic.normal_rotation().is_some(),
                        );
                    }
                    self.updates.push(AtlasUpdate::Clear {
                        page,
                        channel_index: ch_idx,
                        rect: allocation,
                        color: ch.default_fill,
                    });
                }
            }
        }
    }

    fn prune_empty_pages(&mut self) {
        // Keep at least one page alive when active entries remain; drop completely empty
        // pages with zero deferred references when multiple pages exist.
        let mut i = 0;
        let mut pruned = false;
        while i < self.pages.len() {
            if self.pages.len() > 1
                && self.pages[i].allocator.is_empty()
                && self.pages[i].deferred_refs == 0
            {
                let removed = self.pages.remove(i);
                pruned = true;
                self.updates.push(AtlasUpdate::DestroyPage {
                    page: removed.handle,
                });
            } else {
                i += 1;
            }
        }
        if pruned {
            self.rebuild_page_index();
        }
    }

    fn reserve_grid(&self, content_size: Extent) -> Result<Extent> {
        let raw_w = content_size
            .width()
            .checked_add(self.allocation_extra)
            .ok_or_else(|| TexPackerError::Runtime {
                reason: "reserved width overflow".into(),
            })?;
        let raw_h = content_size
            .height()
            .checked_add(self.allocation_extra)
            .ok_or_else(|| TexPackerError::Runtime {
                reason: "reserved height overflow".into(),
            })?;
        let gw = raw_w.div_ceil(self.align);
        let gh = raw_h.div_ceil(self.align);
        Ok(Extent::new(gw, gh)?)
    }

    fn materialize_rect(
        &self,
        grid_rect: Rect,
        content_size: Extent,
        orientation: Orientation,
        page_size: Extent,
    ) -> Result<(Rect, Rect)> {
        let ax = self.origin_offset + grid_rect.x * self.align;
        let ay = self.origin_offset + grid_rect.y * self.align;
        let aw = grid_rect.w * self.align;
        let ah = grid_rect.h * self.align;
        let allocation = Rect::new(ax, ay, aw, ah);
        let oriented = orientation.apply(content_size);
        let content =
            Rect::from_extent(ax + self.content_offset, ay + self.content_offset, oriented);
        if !allocation.contains(&content)
            || !Rect::from_extent(0, 0, page_size).contains(&allocation)
        {
            return Err(TexPackerError::Runtime {
                reason: "materialized runtime allocation escapes page bounds".into(),
            });
        }
        Ok((allocation, content))
    }
}

fn compute_usable_grid(page_size: Extent, min_border: u32, align: u32) -> Result<Extent> {
    let usable_w = page_size
        .width()
        .checked_sub(min_border)
        .map(|v| v / align)
        .unwrap_or(0);
    let usable_h = page_size
        .height()
        .checked_sub(min_border)
        .map(|v| v / align)
        .unwrap_or(0);
    Extent::new(usable_w, usable_h).map_err(|_| TexPackerError::Runtime {
        reason: "runtime page spacing leaves zero usable area".into(),
    })
}

/// Steps page size smoothly towards `max_size` (doubling both dimensions clamped to `max_size`,
/// e.g. `512×512 -> 1024×1024 -> 2048×2048`).
fn step_grow_extent(cur: Extent, max_size: Extent) -> Extent {
    let next_w = cur
        .width()
        .saturating_mul(2)
        .min(max_size.width())
        .max(cur.width());
    let next_h = cur
        .height()
        .saturating_mul(2)
        .min(max_size.height())
        .max(cur.height());
    Extent::new(next_w, next_h).expect("non-zero grown extent")
}

fn align_up(v: u32, align: u32) -> Option<u32> {
    if align <= 1 {
        return Some(v);
    }
    let rem = v % align;
    if rem == 0 {
        Some(v)
    } else {
        v.checked_add(align - rem)
    }
}
