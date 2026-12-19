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
    pub content: Rect,
    pub allocation: Rect,
    pub orientation: Orientation,
    /// Normalized GPU UV bounds `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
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
    pub page_size: Extent,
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

struct LivePage {
    handle: PageHandle,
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

/// Generational-handle dynamic GPU texture atlas with command-stream updates and compaction.
pub struct RuntimeAtlas {
    owner: u32,
    options: RuntimeAtlasOptions,
    origin_offset: u32,
    content_offset: u32,
    allocation_extra: u32,
    align: u32,
    usable_grid: Extent,
    pages: Vec<LivePage>,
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
        let usable_w = options
            .page_size
            .width()
            .checked_sub(min_border)
            .map(|v| v / align)
            .unwrap_or(0);
        let usable_h = options
            .page_size
            .height()
            .checked_sub(min_border)
            .map(|v| v / align)
            .unwrap_or(0);
        let usable_grid = Extent::new(usable_w, usable_h).map_err(|_| TexPackerError::Runtime {
            reason: "runtime page spacing leaves zero usable area".into(),
        })?;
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
            content_offset,
            allocation_extra,
            align,
            usable_grid,
            pages: Vec::new(),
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
        let pw = self.options.page_size.width() as f32;
        let ph = self.options.page_size.height() as f32;
        let c = entry.content;
        Some(LiveRegion {
            page: entry.page,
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

        let layout_opts = LayoutOptions {
            page: PageConstraint::fixed_size(self.options.page_size),
            spacing: self.options.spacing,
            rotation: RotationPolicy::Disallowed,
            search: Search::Fast,
            max_pages: self.options.max_pages,
            ..Default::default()
        };
        let plan = tex_packer_layout::pack(&layout_items, &layout_opts)?;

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
            let allocator = DynamicAllocator::new(self.options.allocator, self.usable_grid)?;
            let cpu_mirror = if self.options.cpu_mirror {
                Some(PixelBuffer::new_filled(
                    self.options.page_size,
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
                size: self.options.page_size,
                format: self.options.format,
                color_space: self.options.color_space,
                background: self.options.background,
            });
            let idx = pages_vec.len();
            pages_vec.push(LivePage {
                handle: page_handle,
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
                        swizzle_tangent_normal: false,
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

        // The dynamic allocator may need more pages than the offline plan predicted.
        if new_pages.len() > self.pages.len() {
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
        self.pages
            .iter()
            .find(|p| p.handle == page)
            .and_then(|p| p.cpu_mirror.as_ref())
    }

    pub fn stats(&self) -> RuntimeStats {
        let mut capacity_area = 0u128;
        let mut allocated_area = 0u128;
        let mut free_area = 0u128;
        let mut free_blocks = 0usize;
        let scale = self.align as u128 * self.align as u128;

        for page in &self.pages {
            let st = page.allocator.stats();
            capacity_area += self.options.page_size.area();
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

        let fits_any = (req_grid.width() <= self.usable_grid.width()
            && req_grid.height() <= self.usable_grid.height())
            || (allow_rot
                && req_grid.height() <= self.usable_grid.width()
                && req_grid.width() <= self.usable_grid.height());
        if !fits_any {
            return Err(TexPackerError::Runtime {
                reason: format!(
                    "texture {}x{} exceeds runtime page usable space",
                    content_size.width(),
                    content_size.height()
                ),
            });
        }

        // Try existing pages first.
        let mut target: Option<(usize, tex_packer_layout::DynamicAlloc)> = None;
        for (idx, page) in self.pages.iter_mut().enumerate() {
            if let Some(alloc) = page.allocator.allocate(req_grid, allow_rot) {
                target = Some((idx, alloc));
                break;
            }
        }

        let mut created_page = false;
        let (page_idx, dyn_alloc) = match target {
            Some(found) => found,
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
                let mut allocator =
                    DynamicAllocator::new(self.options.allocator, self.usable_grid)?;
                let alloc = allocator.allocate(req_grid, allow_rot).ok_or_else(|| {
                    TexPackerError::Runtime {
                        reason: "failed to allocate on brand new runtime page".into(),
                    }
                })?;
                let cpu_mirror = if self.options.cpu_mirror {
                    Some(PixelBuffer::new_filled(
                        self.options.page_size,
                        self.options.format,
                        self.options.color_space,
                        self.options.background,
                        self.options.max_buffer_bytes,
                    )?)
                } else {
                    None
                };
                self.next_page_id = next_id;
                let idx = self.pages.len();
                self.pages.push(LivePage {
                    handle: page_handle,
                    allocator,
                    deferred_refs: 0,
                    cpu_mirror,
                });
                created_page = true;
                (idx, alloc)
            }
        };

        let (allocation, content) =
            match self.materialize_rect(dyn_alloc.rect, content_size, dyn_alloc.orientation) {
                Ok(v) => v,
                Err(e) => {
                    // Roll back allocator state cleanly on failure.
                    self.pages[page_idx].allocator.deallocate(dyn_alloc.token);
                    if created_page {
                        self.pages.pop();
                    }
                    return Err(e);
                }
            };

        let page_handle = self.pages[page_idx].handle;
        let extrude = self.options.spacing.extrude;

        // Stage upload patch BEFORE committing handle/updates so failures stay atomic.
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
                    self.pages[page_idx].allocator.deallocate(dyn_alloc.token);
                    if created_page {
                        self.pages.pop();
                    }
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
                    swizzle_tangent_normal: false,
                },
            ) {
                self.pages[page_idx].allocator.deallocate(dyn_alloc.token);
                if created_page {
                    self.pages.pop();
                }
                return Err(e);
            }
            Some((Rect::new(patch_x, patch_y, patch_w, patch_h), patch))
        } else {
            None
        };

        // Infallible commit phase:
        if created_page {
            self.updates.push(AtlasUpdate::CreatePage {
                page: page_handle,
                size: self.options.page_size,
                format: self.options.format,
                color_space: self.options.color_space,
                background: self.options.background,
            });
        }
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
                        swizzle_tangent_normal: false,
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
            if let Some(live_page) = self.pages.iter_mut().find(|p| p.handle == page) {
                live_page.deferred_refs += 1;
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
        if let Some(live_page) = self.pages.iter_mut().find(|p| p.handle == page) {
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
        while i < self.pages.len() {
            if self.pages.len() > 1
                && self.pages[i].allocator.is_empty()
                && self.pages[i].deferred_refs == 0
            {
                let removed = self.pages.remove(i);
                self.updates.push(AtlasUpdate::DestroyPage {
                    page: removed.handle,
                });
            } else {
                i += 1;
            }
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
            || !Rect::from_extent(0, 0, self.options.page_size).contains(&allocation)
        {
            return Err(TexPackerError::Runtime {
                reason: "materialized runtime allocation escapes page bounds".into(),
            });
        }
        Ok((allocation, content))
    }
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
