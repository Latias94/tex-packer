use super::*;

pub(super) struct LivePage {
    pub(super) handle: PageHandle,
    pub(super) size: Extent,
    pub(super) usable_grid: Extent,
    pub(super) revision: u64,
    pub(super) allocator: DynamicAllocator,
    /// Number of deferred evictions still referencing allocations on this page.
    pub(super) deferred_refs: usize,
    /// Optional CPU backing mirrors, aligned 1:1 with `RuntimeAtlas::channels`.
    pub(super) cpu_mirrors: Vec<PixelBuffer>,
}

impl RuntimeAtlas {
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

    /// Repacks all live entries tightly into fresh clean pages, emitting GPU `CreatePage` ->
    /// `Copy` -> `DestroyPage` commands while keeping every existing [`Handle`] valid!
    ///
    /// Tries the minimum required size and current grown sizes in ascending area order.
    /// Returns zero without changing the atlas if no candidate fits the page and area budgets.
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

        let mut sizes = vec![Extent::new(min_req_w, min_req_h)?];
        sizes.extend(
            self.pages
                .iter()
                .map(|p| p.size)
                .filter(|s| s.width() >= min_req_w && s.height() >= min_req_h),
        );
        sizes.sort_unstable_by_key(|s| (s.area(), s.width(), s.height()));
        sizes.dedup();
        let smallest = sizes[0];
        for size in sizes {
            // A fallback that cannot save space on a single page only churns handles.
            if self.pages.len() == 1 && size == self.pages[0].size && smallest != size {
                continue;
            }
            let count = self.compact_at(&layout_items, size, old_total_area)?;
            if count > 0 {
                return Ok(count);
            }
        }
        Ok(0)
    }

    fn compact_at(
        &mut self,
        layout_items: &[LayoutItem],
        compact_page_size: Extent,
        old_total_area: u128,
    ) -> Result<usize> {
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
        let plan = match tex_packer_layout::pack(layout_items, &layout_opts) {
            Ok(plan) => plan,
            Err(tex_packer_layout::LayoutError::PageLimitExceeded { .. }) => return Ok(0),
            Err(err) => return Err(err.into()),
        };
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

        struct RelocatedSlot {
            slot: usize,
            dst_page: PageHandle,
            token: AllocToken,
            allocation: Rect,
            content: Rect,
        }
        let mut staged_relocations: Vec<RelocatedSlot> = Vec::with_capacity(layout_items.len());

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
                    if new_pages.len() >= self.pages.len()
                        || self
                            .options
                            .max_pages
                            .is_some_and(|limit| new_pages.len() >= limit as usize)
                    {
                        return Ok(0);
                    }
                    let idx = alloc_fresh_page(
                        &mut staged_next_page_id,
                        &mut new_pages,
                        &mut staged_updates,
                    )?;
                    let Some(alloc) = new_pages[idx].allocator.allocate(req_grid, false) else {
                        return Ok(0);
                    };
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
                && let Some(&old_idx) = self.page_index_by_handle.get(&src_page)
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

    pub(super) fn allocate_internal(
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

        // Stage every fallible conversion before publishing page or mirror changes.
        let fresh = matches!(staged, StagedPlacement::CreateFresh { .. });
        let primary = if self.masks_secondary() {
            channel_pixels
                .iter()
                .find(|(index, _)| *index == 0)
                .map(|&(_, view)| view)
        } else {
            None
        };
        let mut staged_uploads = Vec::with_capacity(channel_pixels.len());
        let mut provided = vec![None; self.channels.len()];
        for &(channel, view) in channel_pixels {
            match self.stage_patch(channel, view, primary, content, dyn_alloc.orientation) {
                Ok((rect, patch)) => {
                    provided[channel] = Some(rect);
                    staged_uploads.push((channel, rect, patch));
                }
                Err(err) => {
                    rollback_existing(self, &staged);
                    return Err(err);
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

        if !fresh {
            for (channel, dirty) in provided.into_iter().enumerate() {
                if let Some(rect) = dirty {
                    self.clear_margins(page_idx, channel, allocation, rect);
                } else {
                    self.clear_channel(page_idx, channel, allocation);
                }
            }
        }
        for (channel, rect, patch) in staged_uploads {
            self.upload_patch(page_idx, channel, rect, patch);
        }
        Ok(self.register(page_handle, dyn_alloc, content, allocation, key))
    }

    pub(super) fn prune_page(&mut self, handle: PageHandle) {
        let Some(&idx) = self.page_index_by_handle.get(&handle) else {
            return;
        };
        let page = &self.pages[idx];
        if self.pages.len() > 1 && page.deferred_refs == 0 && page.allocator.is_empty() {
            self.pages.swap_remove(idx);
            self.page_index_by_handle.remove(&handle);
            if let Some(moved) = self.pages.get(idx) {
                self.page_index_by_handle.insert(moved.handle, idx);
            }
            self.updates.push(AtlasUpdate::DestroyPage { page: handle });
        }
    }
    pub(super) fn prune_empty_pages(&mut self) {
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

pub(super) fn compute_usable_grid(
    page_size: Extent,
    min_border: u32,
    align: u32,
) -> Result<Extent> {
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

pub(super) fn align_up(v: u32, align: u32) -> Option<u32> {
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
