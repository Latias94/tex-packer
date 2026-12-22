//! Independent GPU-friendly dynamic runtime atlas.
//!
//! Designed around generational handles, token-owned dynamic 2D allocators
//! (`BucketedShelf`, `SplitTreeGuillotine`, `QuadtreeBuddy`), zero-allocation hot-path
//! lookups, GPU command-stream updates (`AtlasUpdate`), frame-fenced deferred reclamation,
//! and handle-preserving compaction/defragmentation.

use std::collections::HashMap;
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
use crate::compositing::{BlitParams, blit};
use crate::error::{Result, TexPackerError};
use crate::pixel::{ColorSpace, DEFAULT_MAX_BUFFER_BYTES, PixelBuffer, PixelFormat, PixelView};
use crate::sampling::GutterMode;

/// Generational handle addressing one live entry in a [`RuntimeAtlas`].
///
/// Stale handles never alias newly allocated entries, and handles remain valid across
/// [`RuntimeAtlas::compact`] relocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Handle {
    // Process-local, scoped to this copy of the library. Never persist a handle.
    owner: u32,
    pub slot: u32,
    pub generation: u32,
}

/// Stable GPU texture page handle emitted in [`AtlasUpdate`] commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageHandle(pub u32);

/// Zero-allocation resolved placement returned by [`RuntimeAtlas::resolve`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveRegion {
    pub page: PageHandle,
    pub page_size: Extent,
    pub page_revision: u64,
    pub content: Rect,
    pub allocation: Rect,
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
    CreatePage {
        page: PageHandle,
        size: Extent,
        format: PixelFormat,
        color_space: ColorSpace,
        background: [u8; 4],
    },
    /// In-place top-left-preserving page expansion (e.g. `512×512 -> 1024×1024 -> 2048×2048`).
    ///
    /// GPU backends should allocate a `new_size` texture initialized to `background`, issue a
    /// single `copy_texture_to_texture` from the old `(0, 0, old_size.w, old_size.h)` to `(0, 0)`
    /// of the new texture, and bind the new texture under the same `page` handle. All existing
    /// pixel `Rect`s and [`Handle`]s remain valid without repack; normalized UVs scale with `new_size`.
    ResizePage {
        page: PageHandle,
        old_size: Extent,
        new_size: Extent,
        format: PixelFormat,
        color_space: ColorSpace,
        background: [u8; 4],
    },
    Upload {
        page: PageHandle,
        rect: Rect,
        pixels: PixelBuffer,
    },
    Copy {
        src_page: PageHandle,
        src_rect: Rect,
        dst_page: PageHandle,
        dst_rect: Rect,
    },
    Clear {
        page: PageHandle,
        rect: Rect,
        color: [u8; 4],
    },
    DestroyPage {
        page: PageHandle,
    },
}

/// Live telemetry for a [`RuntimeAtlas`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RuntimeStats {
    pub num_pages: usize,
    pub live_entries: usize,
    pub deferred_evictions: usize,
    pub capacity_area: u128,
    pub allocated_area: u128,
    pub free_area: u128,
    pub free_blocks: usize,
    pub estimated_gpu_bytes: u128,
}

/// Configuration for [`RuntimeAtlas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeAtlasOptions {
    /// Initial size of newly created GPU texture pages.
    pub page_size: Extent,
    /// Optional upper bound enabling automatic in-place page growth (`ResizePage`) before
    /// spawning additional pages (e.g. CJK dynamic glyph atlas `512×512 -> 1024×1024 -> 2048×2048`).
    /// When `None`, pages stay fixed at `page_size` unless explicitly expanded via [`RuntimeAtlas::grow_page`].
    pub max_page_size: Option<Extent>,
    pub allocator: DynamicAllocatorKind,
    pub spacing: Spacing,
    pub rotation: RotationPolicy,
    pub format: PixelFormat,
    pub color_space: ColorSpace,
    pub max_pages: Option<u32>,
    /// Keep optional CPU pixel backing mirrors per page (disabled by default to save RAM).
    pub cpu_mirror: bool,
    /// Emit `AtlasUpdate::Clear` on evicted regions when reclaimed.
    pub clear_on_evict: bool,
    pub background: [u8; 4],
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
            max_pages: None,
            cpu_mirror: false,
            clear_on_evict: false,
            background: [0, 0, 0, 0],
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES,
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
    cpu_mirror: Option<PixelBuffer>,
}

struct EntrySlot {
    generation: u32,
    active: bool,
    page: PageHandle,
    token: AllocToken,
    content: Rect,
    allocation: Rect,
    orientation: Orientation,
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
/// growth, and compaction.
pub struct RuntimeAtlas {
    owner: u32,
    options: RuntimeAtlasOptions,
    origin_offset: u32,
    min_border: u32,
    content_offset: u32,
    allocation_extra: u32,
    align: u32,
    max_page_size: Extent,
    max_usable_grid: Extent,
    layout_revision: u64,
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
    pub fn new(options: RuntimeAtlasOptions) -> Result<Self> {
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
            origin_offset,
            min_border,
            content_offset,
            allocation_extra,
            align,
            max_page_size,
            max_usable_grid,
            layout_revision: 0,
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
        // Stage CPU mirror expansion before mutating allocator so OOM stays atomic.
        let staged_mirror = if let Some(old_mirror) = &self.pages[page_idx].cpu_mirror {
            let mut next = PixelBuffer::new_filled(
                new_size,
                self.options.format,
                self.options.color_space,
                self.options.background,
                self.options.max_buffer_bytes,
            )?;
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
            Some(next)
        } else {
            None
        };

        self.pages[page_idx].allocator.grow(new_usable_grid)?;
        self.pages[page_idx].size = new_size;
        self.pages[page_idx].usable_grid = new_usable_grid;
        self.pages[page_idx].revision += 1;
        if let Some(next_mirror) = staged_mirror {
            self.pages[page_idx].cpu_mirror = Some(next_mirror);
        }
        self.layout_revision += 1;
        self.updates.push(AtlasUpdate::ResizePage {
            page,
            old_size,
            new_size,
            format: self.options.format,
            color_space: self.options.color_space,
            background: self.options.background,
        });
        Ok(())
    }

    /// Overwrites the pixel contents of an existing live `handle` in-place (requiring matching
    /// unrotated logical dimensions) and emits [`AtlasUpdate::Upload`].
    pub fn update(&mut self, handle: Handle, pixels: PixelView<'_>) -> Result<()> {
        if handle.owner != self.owner {
            return Err(TexPackerError::Runtime {
                reason: "handle does not belong to this RuntimeAtlas".into(),
            });
        }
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
        let mut patch = PixelBuffer::new_filled(
            Extent::new(patch_w, patch_h)?,
            self.options.format,
            self.options.color_space,
            self.options.background,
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
                normal_rotation: None,
            },
        )?;
        let dirty_rect = Rect::new(patch_x, patch_y, patch_w, patch_h);
        let page_handle = entry.page;
        if let Some(&p_idx) = self.page_index_by_handle.get(&page_handle)
            && let Some(mirror) = &mut self.pages[p_idx].cpu_mirror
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
            rect: dirty_rect,
            pixels: patch,
        });
        Ok(())
    }

    /// Allocates space for a sprite of `size` without uploading pixel data.
    pub fn allocate(&mut self, size: Extent) -> Result<Handle> {
        self.allocate_internal(size, None, None)
    }

    /// Allocates space and emits an [`AtlasUpdate::Upload`] command for `pixels`
    /// (plus updates the optional CPU mirror).
    pub fn insert(&mut self, pixels: PixelView<'_>) -> Result<Handle> {
        self.allocate_internal(pixels.size(), None, Some(pixels))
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
        self.allocate_internal(pixels.size(), Some(key), Some(pixels))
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
            let cpu_mirror = if self.options.cpu_mirror {
                Some(PixelBuffer::new_filled(
                    compact_page_size,
                    self.options.format,
                    self.options.color_space,
                    self.options.background,
                    self.options.max_buffer_bytes,
                )?)
            } else {
                None
            };
            updates_vec.push(AtlasUpdate::CreatePage {
                page: page_handle,
                size: compact_page_size,
                format: self.options.format,
                color_space: self.options.color_space,
                background: self.options.background,
            });
            let idx = pages_vec.len();
            pages_vec.push(LivePage {
                handle: page_handle,
                size: compact_page_size,
                usable_grid: compact_usable_grid,
                revision: 0,
                allocator,
                deferred_refs: 0,
                cpu_mirror,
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
                && let Some(src_buf) = &self.pages[old_idx].cpu_mirror
                && let Some(dst_buf) = &mut new_pages[dst_idx].cpu_mirror
            {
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

    /// Reads the optional CPU pixel mirror for `page` (only populated when `cpu_mirror: true`).
    pub fn page_pixels(&self, page: PageHandle) -> Option<&PixelBuffer> {
        let &idx = self.page_index_by_handle.get(&page)?;
        self.pages[idx].cpu_mirror.as_ref()
    }

    pub fn stats(&self) -> RuntimeStats {
        let mut capacity_area = 0u128;
        let mut allocated_area = 0u128;
        let mut free_area = 0u128;
        let mut free_blocks = 0usize;
        let scale = self.align as u128 * self.align as u128;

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
            estimated_gpu_bytes: capacity_area * self.options.format.bytes_per_pixel() as u128,
        }
    }

    fn allocate_internal(
        &mut self,
        content_size: Extent,
        key: Option<Box<str>>,
        pixels: Option<PixelView<'_>>,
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
        if pixels.is_some() {
            let pw = content_size.width().checked_add(extrude.saturating_mul(2));
            let ph = content_size.height().checked_add(extrude.saturating_mul(2));
            let (Some(pw), Some(ph)) = (pw, ph) else {
                return Err(TexPackerError::Runtime {
                    reason: "upload patch dimensions overflow u32".into(),
                });
            };
            let req_bytes = pw as u128 * ph as u128 * self.options.format.bytes_per_pixel() as u128;
            if req_bytes > self.options.max_buffer_bytes as u128 {
                return Err(TexPackerError::AllocationLimitExceeded {
                    requested: req_bytes,
                    limit: self.options.max_buffer_bytes,
                });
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
                next_mirror: Option<PixelBuffer>,
                alloc: tex_packer_layout::DynamicAlloc,
            },
            CreateFresh {
                page_handle: PageHandle,
                next_page_id: u32,
                size: Extent,
                grid: Extent,
                allocator: DynamicAllocator,
                mirror: Option<PixelBuffer>,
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
        //    page without mutating `self` until every fallible step (mirror + upload patch) succeeds.
        if staged.is_none() && self.options.max_page_size.is_some() {
            let bpp = self.options.format.bytes_per_pixel() as u128;
            'find_grow: for (idx, page) in self.pages.iter().enumerate() {
                if page.size == self.max_page_size {
                    continue;
                }
                let mut cand_size = page.size;
                while cand_size != self.max_page_size {
                    cand_size = step_grow_extent(cand_size, self.max_page_size);
                    // Skip grown sizes whose CPU mirror would exceed `max_buffer_bytes` so we can
                    // still fall back cleanly to creating a smaller fresh page within budget.
                    if self.options.cpu_mirror
                        && cand_size.area() * bpp > self.options.max_buffer_bytes as u128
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
                        let next_mirror = if let Some(old_mirror) = &page.cpu_mirror {
                            let mut next = PixelBuffer::new_filled(
                                cand_size,
                                self.options.format,
                                self.options.color_space,
                                self.options.background,
                                self.options.max_buffer_bytes,
                            )?;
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
                            Some(next)
                        } else {
                            None
                        };
                        staged = Some(StagedPlacement::GrowExisting {
                            page_idx: idx,
                            page_handle: page.handle,
                            old_size: page.size,
                            new_size: cand_size,
                            new_grid: cand_grid,
                            next_allocator: trial,
                            next_mirror,
                            alloc,
                        });
                        break 'find_grow;
                    }
                }
            }
        }

        // 3. Otherwise stage a fresh page (strictly capped at `self.max_page_size`, testing actual
        //    allocator fit on each stepped size so QuadtreeBuddy granularity is respected).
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
                let mirror = if self.options.cpu_mirror {
                    Some(PixelBuffer::new_filled(
                        fresh_size,
                        self.options.format,
                        self.options.color_space,
                        self.options.background,
                        self.options.max_buffer_bytes,
                    )?)
                } else {
                    None
                };
                StagedPlacement::CreateFresh {
                    page_handle,
                    next_page_id: next_id,
                    size: fresh_size,
                    grid: fresh_grid,
                    allocator,
                    mirror,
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

        // Stage upload patch BEFORE committing any page growth, creation, revision bump, or updates!
        let staged_upload = if let Some(view) = pixels {
            let patch_x = content.x - extrude;
            let patch_y = content.y - extrude;
            let patch_w = content.w + extrude * 2;
            let patch_h = content.h + extrude * 2;
            let mut patch = match PixelBuffer::new_filled(
                Extent::new(patch_w, patch_h)?,
                self.options.format,
                self.options.color_space,
                self.options.background,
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
                    normal_rotation: None,
                },
            ) {
                rollback_existing(self, &staged);
                return Err(e);
            }
            Some((Rect::new(patch_x, patch_y, patch_w, patch_h), patch))
        } else {
            None
        };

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
                next_mirror,
                ..
            } => {
                let page = &mut self.pages[page_idx];
                page.allocator = next_allocator;
                page.size = new_size;
                page.usable_grid = new_grid;
                page.revision += 1;
                if let Some(m) = next_mirror {
                    page.cpu_mirror = Some(m);
                }
                self.layout_revision += 1;
                self.updates.push(AtlasUpdate::ResizePage {
                    page: page_handle,
                    old_size,
                    new_size,
                    format: self.options.format,
                    color_space: self.options.color_space,
                    background: self.options.background,
                });
                page_idx
            }
            StagedPlacement::CreateFresh {
                page_handle,
                next_page_id,
                size,
                grid,
                allocator,
                mirror,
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
                    cpu_mirror: mirror,
                });
                self.page_index_by_handle.insert(page_handle, idx);
                self.updates.push(AtlasUpdate::CreatePage {
                    page: page_handle,
                    size,
                    format: self.options.format,
                    color_space: self.options.color_space,
                    background: self.options.background,
                });
                idx
            }
        };

        if let Some((dirty_rect, patch)) = staged_upload {
            if let Some(mirror) = &mut self.pages[page_idx].cpu_mirror {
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
                rect: dirty_rect,
                pixels: patch,
            });
        }

        let handle = if let Some(slot_idx) = self.free_entries.pop() {
            let slot = &mut self.entries[slot_idx as usize];
            slot.active = true;
            slot.page = page_handle;
            slot.token = dyn_alloc.token;
            slot.content = content;
            slot.allocation = allocation;
            slot.orientation = dyn_alloc.orientation;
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
                if let Some(mirror) = &mut live_page.cpu_mirror {
                    clear_rect(mirror, allocation, self.options.background);
                }
                self.updates.push(AtlasUpdate::Clear {
                    page,
                    rect: allocation,
                    color: self.options.background,
                });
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

fn clear_rect(buf: &mut PixelBuffer, rect: Rect, color: [u8; 4]) {
    let fmt = buf.format();
    let bpp = fmt.bytes_per_pixel();
    let stride = buf.stride();
    let w = buf.width();
    let h = buf.height();
    let bytes = buf.bytes_mut();
    let x1 = (rect.x + rect.w).min(w);
    let y1 = (rect.y + rect.h).min(h);
    for y in rect.y..y1 {
        let row_start = y as usize * stride;
        for x in rect.x..x1 {
            let off = row_start + x as usize * bpp;
            match fmt {
                PixelFormat::R8 => bytes[off] = color[0],
                PixelFormat::Rg8 => {
                    bytes[off] = color[0];
                    bytes[off + 1] = color[1];
                }
                PixelFormat::Rgb8 => bytes[off..off + 3].copy_from_slice(&color[..3]),
                PixelFormat::Rgba8 => bytes[off..off + 4].copy_from_slice(&color),
                PixelFormat::Bgra8 => {
                    bytes[off] = color[2];
                    bytes[off + 1] = color[1];
                    bytes[off + 2] = color[0];
                    bytes[off + 3] = color[3];
                }
            }
        }
    }
}
