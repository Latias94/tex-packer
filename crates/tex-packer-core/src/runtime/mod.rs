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

mod commands;
mod fences;
mod pages;
mod slots;

pub use commands::{AtlasUpdate, WGPU_COPY_BYTES_PER_ROW_ALIGNMENT, align_upload_rows};
use fences::{DeferredFree, RetiredPage};
use pages::{LivePage, align_up, compute_usable_grid};
use slots::{EntrySlot, Lru};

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

/// Live telemetry for a [`RuntimeAtlas`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RuntimeStats {
    /// Current page count, excluding retired pages.
    pub num_pages: usize,
    /// Old texture pages awaiting GPU fence completion after compaction.
    pub retired_pages: usize,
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
    /// Bleed primary sRGB colors into transparent texels before extrusion.
    pub alpha_bleed: bool,
    /// Alpha cutoff for bleed seeds, in 8-bit units.
    pub bleed_threshold: u8,
    /// Premultiply color channels in linear light before extrusion.
    pub premultiplied_alpha: bool,
    /// Use primary source alpha to dilate accompanying secondary maps when bleeding.
    pub mask_secondary_channels: bool,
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
            alpha_bleed: false,
            bleed_threshold: 0,
            premultiplied_alpha: false,
            mask_secondary_channels: true,
        }
    }
}

impl RuntimeAtlasOptions {
    /// Bleed primary sRGB colors into transparent texels before extrusion.
    #[must_use]
    pub fn with_alpha_bleed(mut self, value: bool) -> Self {
        self.alpha_bleed = value;
        self
    }
    /// Alpha cutoff for bleed seeds, in 8-bit units.
    #[must_use]
    pub fn with_bleed_threshold(mut self, value: u8) -> Self {
        self.bleed_threshold = value;
        self
    }
    /// Premultiply color channels in linear light before extrusion.
    #[must_use]
    pub fn with_premultiplied_alpha(mut self, value: bool) -> Self {
        self.premultiplied_alpha = value;
        self
    }
    /// Use primary source alpha to dilate accompanying secondary maps when bleeding.
    #[must_use]
    pub fn with_mask_secondary_channels(mut self, value: bool) -> Self {
        self.mask_secondary_channels = value;
        self
    }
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
            ..Self::default()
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
    lru: Lru,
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
            lru: Lru::new(),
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

    /// Allocates space for a sprite of `size` without uploading pixel data.
    ///
    /// Existing pages are cleared to each channel's default fill before reuse.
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
            retired_pages: self.retired_pages.len(),
            capacity_area,
            allocated_area,
            free_area,
            free_blocks,
            estimated_gpu_bytes: capacity_area * total_bpp,
        }
    }
}
