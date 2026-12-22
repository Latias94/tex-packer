//! Staged offline packing. Start with [`Atlas::prepare`], then use [`PreparedAtlas::layout`]
//! or [`PreparedAtlas::layout_incremental`]. Bind the result with [`PreparedAtlas::bind`]
//! to validate it once and stream individual page and channel pairs through [`RenderPlan`].

use std::collections::{HashMap, HashSet};

use tex_packer_layout::{
    Extent, LayoutItem, LayoutOptions, Orientation, Rect, RotationPolicy, Spacing,
};
use xxhash_rust::xxh3::Xxh3;

use crate::atlas::{
    Atlas, AtlasMeta, DuplicateKeys, EmptySpritePolicy, Options, PageInfo, Region, RenderedPage,
    SourceGeometry, SpriteInfo, TrimMode,
};
use crate::channel::{ChannelSemantic, ChannelSpec, SpriteInput};
use crate::compositing::{
    BlitParams, blit, decode_normal_pixel_f32, encode_normal_pixel_f32, reconstruct_normal_z_u8,
};
use crate::error::{Result, TexPackerError};
use crate::pixel::{PixelBuffer, PixelFormat, PixelView, channel_fill_f32};
use crate::polygon::{SpritePolygon, extract_tight_polygon};
use crate::sampling::{
    AlphaMaskRef, AlphaMode, BleedScratch, GutterMode, SamplingOptions,
    alpha_bleed_rgba_with_scratch, dilate_masked_channel_ref, downsample_alpha_mask_f32,
    downsample_sprite_mip_masked_ref, premultiply_color, premultiply_rgba,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ContentFingerprint {
    w: u32,
    h: u32,
    page_group: Option<u32>,
    hash: u64,
}

struct PreparedSprite<'a> {
    key: Box<str>,
    /// Views indexed by `options.channels` order (`None` means missing optional channel -> fill with `default_fill`).
    channel_views: Vec<Option<PixelView<'a>>>,
    source: SourceGeometry,
    /// True when collapsed by `EmptySpritePolicy::TransparentPixel` (renders pure `[0,0,0,0]` on primary, `default_fill` on secondary).
    force_transparent_pixel: bool,
    pivot: Option<[f32; 2]>,
    nine_slice: Option<[u32; 4]>,
    allow_rotation: bool,
    page_group: Option<u32>,
    polygon: Option<SpritePolygon>,
    group_index: usize,
}

struct ContentGroup {
    canonical_sprite: usize,
    content_size: Extent,
    allow_rotation: bool,
    page_group: Option<u32>,
}

/// Analyzed, deduplicated, zero-copy intermediate state produced by [`Atlas::prepare`].
///
/// Separates analysis from layout and streaming page rendering so callers can inspect layout
/// metrics before allocating pixel buffers and render/encode/drop one page at a time.
pub struct PreparedAtlas<'a> {
    options: &'a Options,
    effective_spacing: Spacing,
    channels: Vec<ChannelSpec>,
    sprites: Vec<PreparedSprite<'a>>,
    groups: Vec<ContentGroup>,
}

/// Validated atlas and its reverse index. Borrowing both inputs prevents stale
/// lookups when either the layout or the prepared sprites change.
pub struct RenderPlan<'job, 'pixels> {
    prepared: &'job PreparedAtlas<'pixels>,
    atlas: &'job Atlas,
    region_to_sprite: Vec<Option<usize>>,
}

impl RenderPlan<'_, '_> {
    /// Renders one page using the index shared by the entire job.
    pub fn render_page(&self, page_index: u32, channel_index: usize) -> Result<RenderedPage> {
        self.prepared.render_indexed(
            self.atlas,
            &self.region_to_sprite,
            page_index,
            channel_index,
        )
    }
}

impl<'a> PreparedAtlas<'a> {
    pub(crate) fn build(inputs: &'a [SpriteInput<'a>], options: &'a Options) -> Result<Self> {
        if inputs.is_empty() {
            return Err(TexPackerError::EmptyInput);
        }
        if options.channels.is_empty() {
            return Err(TexPackerError::InvalidChannel {
                reason: "at least one output channel must be configured".into(),
            });
        }

        // Validate unique channel names and semantic/format compatibility.
        let mut channel_index_by_name = HashMap::with_capacity(options.channels.len());
        for (idx, spec) in options.channels.iter().enumerate() {
            if spec.name.trim().is_empty() {
                return Err(TexPackerError::InvalidChannel {
                    reason: "channel name must not be empty".into(),
                });
            }
            if matches!(spec.semantic, ChannelSemantic::TangentNormal { .. })
                && matches!(spec.format, PixelFormat::R8 | PixelFormat::R16)
            {
                return Err(TexPackerError::InvalidChannel {
                    reason: format!(
                        "channel '{}' cannot use single-channel {:?} for TangentNormal",
                        spec.name, spec.format
                    ),
                });
            }
            if channel_index_by_name
                .insert(spec.name.as_str(), idx)
                .is_some()
            {
                return Err(TexPackerError::InvalidChannel {
                    reason: format!("duplicate channel specification '{}'", spec.name),
                });
            }
        }

        let effective_spacing = options.sampling.effective_spacing(options.spacing)?;
        let any_forbids_rotation = options
            .channels
            .iter()
            .any(|c| c.semantic.forbids_rotation());

        let mut seen_keys = HashSet::with_capacity(inputs.len());
        let mut prepared = Vec::with_capacity(inputs.len());

        for input in inputs {
            if input.key.is_empty() {
                return Err(TexPackerError::InvalidDocument {
                    reason: "sprite key must not be empty".into(),
                });
            }
            if let Some(p) = input.pivot
                && (!p[0].is_finite() || !p[1].is_finite())
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("sprite '{}' has non-finite pivot", input.key),
                });
            }
            if matches!(options.duplicate_keys, DuplicateKeys::Error)
                && !seen_keys.insert(input.key.as_str())
            {
                return Err(TexPackerError::DuplicateKey {
                    key: input.key.clone(),
                });
            }

            let mut views: Vec<Option<PixelView<'a>>> = vec![None; options.channels.len()];
            let mut primary_size: Option<Extent> = None;

            for (ch_name, view) in &input.channels {
                let Some(&ch_idx) = channel_index_by_name.get(ch_name.as_str()) else {
                    return Err(TexPackerError::InvalidChannel {
                        reason: format!(
                            "sprite '{}' references unconfigured channel '{ch_name}'",
                            input.key
                        ),
                    });
                };
                if views[ch_idx].is_some() {
                    return Err(TexPackerError::InvalidChannel {
                        reason: format!(
                            "sprite '{}' supplies duplicate channel '{ch_name}'",
                            input.key
                        ),
                    });
                }
                if let Some(expected) = primary_size {
                    if view.size() != expected {
                        return Err(TexPackerError::InvalidChannel {
                            reason: format!(
                                "sprite '{}' channel '{ch_name}' size {}x{} differs from primary channel {}x{}",
                                input.key,
                                view.width(),
                                view.height(),
                                expected.width(),
                                expected.height()
                            ),
                        });
                    }
                } else {
                    primary_size = Some(view.size());
                }
                views[ch_idx] = Some(*view);
            }

            let Some(primary_view) = views[0] else {
                return Err(TexPackerError::InvalidChannel {
                    reason: format!(
                        "sprite '{}' is missing primary channel '{}'",
                        input.key, options.channels[0].name
                    ),
                });
            };
            let orig_size = primary_view.size();

            // Cache-friendly row-major trimming on primary channel.
            let (crop, force_transparent_pixel) = match options.trim {
                TrimMode::None => (Rect::from_extent(0, 0, orig_size), false),
                TrimMode::Alpha { threshold, empty } => {
                    match compute_trim_rect_row_major(primary_view, threshold) {
                        Some(crop) => (crop, false),
                        None => match empty {
                            EmptySpritePolicy::Keep => (Rect::from_extent(0, 0, orig_size), false),
                            EmptySpritePolicy::TransparentPixel => (Rect::new(0, 0, 1, 1), true),
                            EmptySpritePolicy::Skip => continue,
                        },
                    }
                }
            };

            let polygon = options.extract_polygons.and_then(|poly_opts| {
                if force_transparent_pixel {
                    None
                } else {
                    extract_tight_polygon(primary_view, crop, poly_opts)
                }
            });

            // Normal-map safety: if any PRESENT channel forbids rotation (e.g. TangentNormal with swizzle=false),
            // automatically force rotation off for this sprite unless no such channel is present.
            let sprite_has_unrotatable_channel = any_forbids_rotation
                && views.iter().enumerate().any(|(ch_idx, v)| {
                    v.is_some() && options.channels[ch_idx].semantic.forbids_rotation()
                });
            let allow_rotation =
                input.allow_rotation.unwrap_or(true) && !sprite_has_unrotatable_channel;

            prepared.push(PreparedSprite {
                key: input.key.clone().into_boxed_str(),
                channel_views: views,
                source: SourceGeometry {
                    original: orig_size,
                    crop,
                },
                force_transparent_pixel,
                pivot: input.pivot,
                nine_slice: input.nine_slice,
                allow_rotation,
                page_group: input.page_group,
                polygon,
                group_index: 0,
            });
        }

        if prepared.is_empty() {
            return Err(TexPackerError::NoPackableInputs);
        }

        // Joint multi-channel deduplication (xxh3 fingerprint + exact byte confirmation).
        let mut groups: Vec<ContentGroup> = Vec::new();
        if options.deduplicate {
            let mut buckets: HashMap<ContentFingerprint, Vec<usize>> =
                HashMap::with_capacity(prepared.len());
            for sprite_idx in 0..prepared.len() {
                let fp = sprite_fingerprint(&prepared[sprite_idx], &options.channels);
                let matched = buckets.get(&fp).and_then(|cand_groups| {
                    cand_groups.iter().copied().find(|&g_idx| {
                        let canon = groups[g_idx].canonical_sprite;
                        sprites_equal_all_channels(
                            &prepared[canon],
                            &prepared[sprite_idx],
                            &options.channels,
                        )
                    })
                });
                if let Some(g_idx) = matched {
                    prepared[sprite_idx].group_index = g_idx;
                    // Intersect rotation permissions across aliased sprites so shared region obeys all aliases.
                    groups[g_idx].allow_rotation &= prepared[sprite_idx].allow_rotation;
                } else {
                    let g_idx = groups.len();
                    let crop = prepared[sprite_idx].source.crop;
                    let content_size = Extent::new(crop.w, crop.h)?;
                    groups.push(ContentGroup {
                        canonical_sprite: sprite_idx,
                        content_size,
                        allow_rotation: prepared[sprite_idx].allow_rotation,
                        page_group: prepared[sprite_idx].page_group,
                    });
                    prepared[sprite_idx].group_index = g_idx;
                    buckets.entry(fp).or_default().push(g_idx);
                }
            }
        } else {
            groups.reserve(prepared.len());
            for (sprite_idx, sprite) in prepared.iter_mut().enumerate() {
                let g_idx = groups.len();
                let crop = sprite.source.crop;
                let content_size = Extent::new(crop.w, crop.h)?;
                groups.push(ContentGroup {
                    canonical_sprite: sprite_idx,
                    content_size,
                    allow_rotation: sprite.allow_rotation,
                    page_group: sprite.page_group,
                });
                sprite.group_index = g_idx;
            }
        }

        Ok(Self {
            options,
            effective_spacing,
            channels: options.channels.clone(),
            sprites: prepared,
            groups,
        })
    }

    /// Effective alpha threshold used for alpha bleeding and secondary-channel alpha masking.
    #[inline]
    fn effective_bleed_threshold(&self) -> u8 {
        self.options
            .sampling
            .bleed_threshold
            .unwrap_or(match self.options.trim {
                TrimMode::Alpha { threshold, .. } => threshold,
                TrimMode::None => 0,
            })
    }

    /// Returns the number of surviving logical sprites after `EmptySpritePolicy::Skip` filtering.
    #[inline]
    pub fn sprite_count(&self) -> usize {
        self.sprites.len()
    }

    /// Runs deterministic geometric layout over unique deduplicated content groups.
    pub fn layout(&self) -> Result<Atlas> {
        let layout_items: Vec<LayoutItem> = self
            .groups
            .iter()
            .enumerate()
            .map(|(g_idx, g)| {
                LayoutItem::from_extent(g_idx as u32, g.content_size)
                    .with_rotation(g.allow_rotation)
                    .with_optional_page_group(g.page_group)
            })
            .collect();

        let layout_opts = LayoutOptions {
            page: self.options.page,
            spacing: self.effective_spacing,
            rotation: self.options.rotation,
            objective: self.options.objective,
            search: self.options.search,
            max_pages: self.options.max_pages,
        };

        let plan = tex_packer_layout::pack(&layout_items, &layout_opts)?;

        // Map `group_index -> flat region_index` while preserving page-grouped contiguous regions.
        let mut group_to_region = vec![0u32; self.groups.len()];
        let mut regions = Vec::with_capacity(self.groups.len());
        let mut pages = Vec::with_capacity(plan.pages().len());

        for page in plan.pages() {
            let r_start = regions.len();
            for p in plan.page_placements(page.index() as usize) {
                let region_index = regions.len() as u32;
                group_to_region[p.item_id as usize] = region_index;
                regions.push(Region {
                    page_index: p.page_index,
                    content: p.content,
                    allocation: p.allocation,
                    orientation: p.orientation,
                });
            }
            let r_end = regions.len();
            pages.push(PageInfo {
                index: page.index(),
                size: page.size(),
                regions_range: r_start..r_end,
            });
        }

        // Preserve original input order for logical sprites!
        let sprites = self
            .sprites
            .iter()
            .map(|s| SpriteInfo {
                key: s.key.clone(),
                region_index: group_to_region[s.group_index],
                source: s.source,
                pivot: s.pivot,
                nine_slice: s.nine_slice,
                polygon: s.polygon.clone(),
            })
            .collect();

        let sp = self.effective_spacing;
        let meta = AtlasMeta {
            app: "tex-packer".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            spacing: [sp.border, sp.gap, sp.extrude, sp.align],
            mip_levels: self.options.sampling.mip_levels,
            alpha_bleed: self.options.sampling.alpha_bleed,
            bleed_threshold: self.effective_bleed_threshold(),
            mask_secondary_channels: self.options.sampling.mask_secondary_channels,
            premultiplied_alpha: self.options.sampling.alpha_mode == AlphaMode::Premultiplied,
        };

        let atlas = Atlas {
            pages,
            regions,
            sprites,
            channels: self.channels.clone(),
            meta,
            animations: Vec::new(),
            textures: Vec::new(),
        };
        validate_mip_levels_for_pages(&atlas)?;
        Ok(atlas)
    }

    /// Runs an incremental UV-stable layout seeded from a `previous` [`Atlas`].
    ///
    /// Unchanged sprites (same key, content size, orientation permission, and compatible spacing/page
    /// constraints) retain their exact `(page_index, allocation, content, orientation)` coordinates.
    pub fn layout_incremental(&self, previous: &Atlas) -> Result<Atlas> {
        self.layout_incremental_with_unchanged(previous, None)
    }

    /// Runs an incremental UV-stable layout with an optional set of known-unchanged sprite keys.
    ///
    /// Two-pass pinning guarantees unmodified sprites keep their original physical regions before
    /// any modified same-size alias can claim them (solving dedup group split collisions). Also
    /// preserves interior empty pages when later pages still hold pinned sprites (only trimming
    /// trailing empty pages) so pinned `page_index` values never shift.
    pub fn layout_incremental_with_unchanged(
        &self,
        previous: &Atlas,
        unchanged_keys: Option<&HashSet<&str>>,
    ) -> Result<Atlas> {
        let sp = self.effective_spacing;
        if previous.pages.is_empty()
            || previous.meta.spacing != [sp.border, sp.gap, sp.extrude, sp.align]
        {
            return self.layout();
        }
        let max_valid = self.options.page.max_valid_size()?;
        if self
            .options
            .max_pages
            .is_some_and(|limit| previous.pages.len() > limit as usize)
        {
            return self.layout();
        }
        for page in &previous.pages {
            if !self.options.page.is_valid_page_size(page.size)
                || (self.options.page.fixed && page.size != max_valid)
            {
                return self.layout();
            }
        }

        let align = sp.align.max(1);
        let Some(origin_offset) = sp.border.checked_next_multiple_of(align) else {
            return self.layout();
        };
        let Some(alloc_extra) = sp
            .extrude
            .checked_mul(2)
            .and_then(|e| e.checked_add(sp.gap))
        else {
            return self.layout();
        };
        let Some(content_offset) = sp.extrude.checked_add(sp.gap / 2) else {
            return self.layout();
        };

        let mut prev_by_key: HashMap<&str, Region> = HashMap::with_capacity(previous.sprites.len());
        for s in &previous.sprites {
            if let Some(&reg) = previous.regions.get(s.region_index as usize) {
                prev_by_key.entry(s.key.as_ref()).or_insert(reg);
            }
        }

        let mut group_members: Vec<Vec<usize>> = vec![Vec::new(); self.groups.len()];
        for (s_idx, s) in self.sprites.iter().enumerate() {
            group_members[s.group_index].push(s_idx);
        }

        let mut page_placed: Vec<Vec<(usize, Region)>> = vec![Vec::new(); previous.pages.len()];
        let mut pinned_group = vec![false; self.groups.len()];

        // Pass 1: Pin groups containing a known-unchanged sprite first; Pass 2: pin remaining compatible groups.
        let passes: &[bool] = if unchanged_keys.is_some() {
            &[true, false]
        } else {
            &[false]
        };
        for &only_unchanged in passes {
            for (g_idx, g) in self.groups.iter().enumerate() {
                if pinned_group[g_idx] {
                    continue;
                }
                for &s_idx in &group_members[g_idx] {
                    let key = self.sprites[s_idx].key.as_ref();
                    if only_unchanged
                        && let Some(set) = unchanged_keys
                        && !set.contains(key)
                    {
                        continue;
                    }
                    let Some(&prev_reg) = prev_by_key.get(key) else {
                        continue;
                    };
                    let p_idx = prev_reg.page_index as usize;
                    let Some(prev_page) = previous.pages.get(p_idx) else {
                        continue;
                    };
                    if prev_reg.orientation == Orientation::Rotated90Cw
                        && (!g.allow_rotation || self.options.rotation != RotationPolicy::Allowed)
                    {
                        continue;
                    }
                    let oriented = prev_reg.orientation.apply(g.content_size);
                    if prev_reg.content.w != oriented.width()
                        || prev_reg.content.h != oriented.height()
                    {
                        continue;
                    }
                    let Some(expected_aw) = oriented
                        .width()
                        .checked_add(alloc_extra)
                        .and_then(|v| v.checked_next_multiple_of(align))
                    else {
                        continue;
                    };
                    let Some(expected_ah) = oriented
                        .height()
                        .checked_add(alloc_extra)
                        .and_then(|v| v.checked_next_multiple_of(align))
                    else {
                        continue;
                    };
                    let alloc = prev_reg.allocation;
                    if alloc.w != expected_aw
                        || alloc.h != expected_ah
                        || alloc.x < origin_offset
                        || alloc.y < origin_offset
                        || !(alloc.x - origin_offset).is_multiple_of(align)
                        || !(alloc.y - origin_offset).is_multiple_of(align)
                        || alloc.end_x() + sp.border as u64 > prev_page.size.width() as u64
                        || alloc.end_y() + sp.border as u64 > prev_page.size.height() as u64
                        || prev_reg.content.x != alloc.x.saturating_add(content_offset)
                        || prev_reg.content.y != alloc.y.saturating_add(content_offset)
                    {
                        continue;
                    }
                    let overlaps = page_placed[p_idx]
                        .iter()
                        .any(|(_, existing)| existing.allocation.intersects(&alloc));
                    if overlaps {
                        continue;
                    }
                    page_placed[p_idx].push((g_idx, prev_reg));
                    pinned_group[g_idx] = true;
                    break;
                }
            }
        }

        // Enforce co-page affinity invariants across pinned groups: if members of the same
        // `page_group` were previously split across multiple pages, unpin the entire group
        // so it can be placed atomically together.
        let mut pg_pinned_page: HashMap<u32, Option<usize>> = HashMap::new();
        for (p_idx, regs) in page_placed.iter().enumerate() {
            for &(g_idx, _) in regs {
                if let Some(pg) = self.groups[g_idx].page_group {
                    pg_pinned_page
                        .entry(pg)
                        .and_modify(|slot| {
                            if *slot != Some(p_idx) {
                                *slot = None;
                            }
                        })
                        .or_insert(Some(p_idx));
                }
            }
        }
        for regs in &mut page_placed {
            regs.retain(|&(g_idx, _)| {
                if let Some(pg) = self.groups[g_idx].page_group
                    && pg_pinned_page.get(&pg).copied().flatten().is_none()
                {
                    pinned_group[g_idx] = false;
                    return false;
                }
                true
            });
        }

        let unpinned: Vec<usize> = (0..self.groups.len())
            .filter(|&g_idx| !pinned_group[g_idx])
            .collect();

        if page_placed.iter().all(Vec::is_empty) {
            return self.layout();
        }

        // Pack newly added or changed groups into free gaps on existing pages first.
        // Co-page groups whose peers are already pinned on a specific page MUST fit atomically
        // onto that same page; otherwise the entire co-page group is unpinned and packed fresh.
        let mut unpinned_by_pg: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut unpinned_free: Vec<usize> = Vec::new();
        for g_idx in unpinned {
            if let Some(pg) = self.groups[g_idx].page_group {
                unpinned_by_pg.entry(pg).or_default().push(g_idx);
            } else {
                unpinned_free.push(g_idx);
            }
        }
        unpinned_free.sort_by(|&a, &b| {
            let ea = self.groups[a].content_size;
            let eb = self.groups[b].content_size;
            let aa = ea.width() as u64 * ea.height() as u64;
            let ab = eb.width() as u64 * eb.height() as u64;
            ab.cmp(&aa).then_with(|| a.cmp(&b))
        });

        let min_margin = origin_offset.saturating_add(sp.border);
        let mut page_free_rects: Vec<Vec<Rect>> = previous
            .pages
            .iter()
            .enumerate()
            .map(|(p_idx, prev_page)| {
                let usable_w = (prev_page.size.width().saturating_sub(min_margin) / align) * align;
                let usable_h = (prev_page.size.height().saturating_sub(min_margin) / align) * align;
                if usable_w == 0 || usable_h == 0 {
                    return Vec::new();
                }
                let mut fr = vec![Rect::new(origin_offset, origin_offset, usable_w, usable_h)];
                for &(_, reg) in &page_placed[p_idx] {
                    subtract_rect_from_free_list(&mut fr, reg.allocation);
                }
                fr
            })
            .collect();

        let mut remaining: Vec<usize> = Vec::new();

        // Try placing unpinned members of co-page groups atomically onto their target page.
        let mut pg_keys: Vec<u32> = unpinned_by_pg.keys().copied().collect();
        pg_keys.sort_unstable();
        for pg in pg_keys {
            let mut members = unpinned_by_pg.remove(&pg).unwrap_or_default();
            members.sort_by(|&a, &b| {
                let ea = self.groups[a].content_size;
                let eb = self.groups[b].content_size;
                (eb.width() as u64 * eb.height() as u64)
                    .cmp(&(ea.width() as u64 * ea.height() as u64))
                    .then_with(|| a.cmp(&b))
            });
            let target_pages: Vec<usize> = match pg_pinned_page.get(&pg).copied().flatten() {
                Some(p_idx) => vec![p_idx],
                None => (0..previous.pages.len()).collect(),
            };
            let mut placed_atomically = false;
            for p_idx in target_pages {
                let mut trial_free = page_free_rects[p_idx].clone();
                let mut trial_regs = Vec::with_capacity(members.len());
                let mut all_ok = true;
                for &g_idx in &members {
                    if let Some(reg) = place_group_in_free_rects(
                        &self.groups[g_idx],
                        self.options.rotation,
                        p_idx as u32,
                        alloc_extra,
                        align,
                        content_offset,
                        &mut trial_free,
                    ) {
                        trial_regs.push((g_idx, reg));
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok {
                    page_free_rects[p_idx] = trial_free;
                    page_placed[p_idx].extend(trial_regs);
                    placed_atomically = true;
                    break;
                }
            }
            if !placed_atomically {
                // If some peers were already pinned on an existing page, unpin the whole group
                // so all members travel together into overflow pages.
                if let Some(p_idx) = pg_pinned_page.get(&pg).copied().flatten() {
                    let mut extracted = Vec::new();
                    page_placed[p_idx].retain(|&(g_idx, _)| {
                        if self.groups[g_idx].page_group == Some(pg) {
                            pinned_group[g_idx] = false;
                            extracted.push(g_idx);
                            false
                        } else {
                            true
                        }
                    });
                    if !extracted.is_empty() {
                        // Rebuild free rects for `p_idx` after unpinning this group.
                        let prev_page = &previous.pages[p_idx];
                        let usable_w =
                            (prev_page.size.width().saturating_sub(min_margin) / align) * align;
                        let usable_h =
                            (prev_page.size.height().saturating_sub(min_margin) / align) * align;
                        let mut fr = if usable_w > 0 && usable_h > 0 {
                            vec![Rect::new(origin_offset, origin_offset, usable_w, usable_h)]
                        } else {
                            Vec::new()
                        };
                        for &(_, reg) in &page_placed[p_idx] {
                            subtract_rect_from_free_list(&mut fr, reg.allocation);
                        }
                        page_free_rects[p_idx] = fr;
                        remaining.extend(extracted);
                    }
                }
                remaining.extend(members);
            }
        }

        // Gap-fill ungrouped sprites onto existing pages.
        let mut free_rem = unpinned_free;
        for (p_idx, free_rects) in page_free_rects.iter_mut().enumerate() {
            if free_rem.is_empty() || free_rects.is_empty() {
                continue;
            }
            let mut next_remaining = Vec::new();
            for g_idx in free_rem {
                if let Some(reg) = place_group_in_free_rects(
                    &self.groups[g_idx],
                    self.options.rotation,
                    p_idx as u32,
                    alloc_extra,
                    align,
                    content_offset,
                    free_rects,
                ) {
                    page_placed[p_idx].push((g_idx, reg));
                } else {
                    next_remaining.push(g_idx);
                }
            }
            free_rem = next_remaining;
        }
        remaining.extend(free_rem);

        // Preserve interior empty pages so pinned sprites on higher page indices NEVER shift page_index!
        // Only trim trailing consecutive empty pages.
        let mut final_pages: Vec<(Extent, Vec<(usize, Region)>)> = previous
            .pages
            .iter()
            .zip(page_placed)
            .map(|(p, regs)| (p.size, regs))
            .collect();
        while final_pages.last().is_some_and(|(_, regs)| regs.is_empty()) {
            final_pages.pop();
        }

        // Pack any remaining overflow groups onto fresh pages.
        if !remaining.is_empty() {
            let max_extra = match self.options.max_pages {
                Some(limit) => {
                    let Some(rem) = (limit as usize).checked_sub(final_pages.len()) else {
                        return self.layout();
                    };
                    if rem == 0 {
                        return self.layout();
                    }
                    Some(rem as u32)
                }
                None => None,
            };

            let overflow_items: Vec<LayoutItem> = remaining
                .iter()
                .map(|&g_idx| {
                    let g = &self.groups[g_idx];
                    LayoutItem::from_extent(g_idx as u32, g.content_size)
                        .with_rotation(g.allow_rotation)
                        .with_optional_page_group(g.page_group)
                })
                .collect();
            let layout_opts = LayoutOptions {
                page: self.options.page,
                spacing: self.effective_spacing,
                rotation: self.options.rotation,
                objective: self.options.objective,
                search: self.options.search,
                max_pages: max_extra,
            };
            let overflow_plan = match tex_packer_layout::pack(&overflow_items, &layout_opts) {
                Ok(plan) => plan,
                Err(tex_packer_layout::LayoutError::PageLimitExceeded { .. }) => {
                    // Fallback to full repack when keeping legacy pages prevented fitting in max_pages.
                    return self.layout();
                }
                Err(err) => return Err(err.into()),
            };

            for page in overflow_plan.pages() {
                let page_regs = overflow_plan
                    .page_placements(page.index() as usize)
                    .iter()
                    .map(|p| {
                        (
                            p.item_id as usize,
                            Region {
                                page_index: 0, // assigned below
                                content: p.content,
                                allocation: p.allocation,
                                orientation: p.orientation,
                            },
                        )
                    })
                    .collect();
                final_pages.push((page.size(), page_regs));
            }
        }

        let mut group_to_region = vec![0u32; self.groups.len()];
        let mut regions = Vec::with_capacity(self.groups.len());
        let mut pages = Vec::with_capacity(final_pages.len());

        for (p_idx, (size, mut page_regs)) in final_pages.into_iter().enumerate() {
            // Deterministic region order inside each page.
            page_regs.sort_by_key(|&(g_idx, reg)| (reg.allocation.y, reg.allocation.x, g_idx));
            let r_start = regions.len();
            for (g_idx, mut reg) in page_regs {
                reg.page_index = p_idx as u32;
                let region_index = regions.len() as u32;
                group_to_region[g_idx] = region_index;
                regions.push(reg);
            }
            let r_end = regions.len();
            pages.push(PageInfo {
                index: p_idx as u32,
                size,
                regions_range: r_start..r_end,
            });
        }

        let sprites = self
            .sprites
            .iter()
            .map(|s| SpriteInfo {
                key: s.key.clone(),
                region_index: group_to_region[s.group_index],
                source: s.source,
                pivot: s.pivot,
                nine_slice: s.nine_slice,
                polygon: s.polygon.clone(),
            })
            .collect();

        let meta = AtlasMeta {
            app: "tex-packer".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            spacing: [sp.border, sp.gap, sp.extrude, sp.align],
            mip_levels: self.options.sampling.mip_levels,
            alpha_bleed: self.options.sampling.alpha_bleed,
            bleed_threshold: self.effective_bleed_threshold(),
            mask_secondary_channels: self.options.sampling.mask_secondary_channels,
            premultiplied_alpha: self.options.sampling.alpha_mode == AlphaMode::Premultiplied,
        };

        let atlas = Atlas {
            pages,
            regions,
            sprites,
            channels: self.channels.clone(),
            meta,
            animations: Vec::new(),
            textures: Vec::new(),
        };
        validate_mip_levels_for_pages(&atlas)?;
        Ok(atlas)
    }

    /// Renders a single `(page_index, channel_index)` page (including its per-sprite mip chain
    /// if `sampling.mip_levels > 1`), allowing streaming encode-and-drop workflows.
    pub fn render_page(
        &self,
        atlas: &Atlas,
        page_index: u32,
        channel_index: usize,
    ) -> Result<RenderedPage> {
        self.bind(atlas)?.render_page(page_index, channel_index)
    }

    /// Checks compatibility once for all page/channel tasks, including cached layouts.
    pub fn bind<'job>(&'job self, atlas: &'job Atlas) -> Result<RenderPlan<'job, 'a>> {
        // Strictly validate compatibility between `atlas` and `self` (prevents silent swapped pixels).
        let sp = self.effective_spacing;
        if atlas.channels != self.channels {
            return Err(TexPackerError::InvalidDocument {
                reason: "atlas channels do not match prepared job channels".into(),
            });
        }
        if atlas.meta.spacing != [sp.border, sp.gap, sp.extrude, sp.align] {
            return Err(TexPackerError::InvalidDocument {
                reason: "atlas spacing does not match prepared job spacing".into(),
            });
        }
        let sampling = self.options.sampling;
        if atlas.meta.mip_levels != sampling.mip_levels
            || atlas.meta.alpha_bleed != sampling.alpha_bleed
            || atlas.meta.bleed_threshold != self.effective_bleed_threshold()
            || atlas.meta.mask_secondary_channels != sampling.mask_secondary_channels
            || atlas.meta.premultiplied_alpha != (sampling.alpha_mode == AlphaMode::Premultiplied)
        {
            return Err(TexPackerError::InvalidDocument {
                reason: "atlas sampling metadata does not match prepared options".into(),
            });
        }
        if atlas.sprites.len() != self.sprites.len() {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "atlas sprite count {} does not match prepared job sprite count {}",
                    atlas.sprites.len(),
                    self.sprites.len()
                ),
            });
        }
        validate_mip_levels_for_pages(atlas)?;

        // Build validated reverse map `region_index -> canonical_sprite` and verify co-page groups.
        let mut region_to_sprite: Vec<Option<usize>> = vec![None; atlas.regions.len()];
        let mut group_page: HashMap<u32, u32> = HashMap::new();
        for (s_idx, info) in atlas.sprites.iter().enumerate() {
            let prep = &self.sprites[s_idx];
            if info.key != prep.key || info.source != prep.source {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "atlas sprite {} ('{}') does not match prepared sprite ('{}')",
                        s_idx, info.key, prep.key
                    ),
                });
            }
            let reg = atlas
                .regions
                .get(info.region_index as usize)
                .ok_or_else(|| TexPackerError::InvalidDocument {
                    reason: format!("sprite '{}' region_index out of bounds", info.key),
                })?;
            if let Some(pg) = prep.page_group {
                if let Some(&expected_page) = group_page.get(&pg) {
                    if expected_page != reg.page_index {
                        return Err(TexPackerError::InvalidDocument {
                            reason: format!(
                                "sprite '{}' violates co-page group {} (expected page {}, found page {})",
                                info.key, pg, expected_page, reg.page_index
                            ),
                        });
                    }
                } else {
                    group_page.insert(pg, reg.page_index);
                }
            }
            let expected = reg
                .orientation
                .apply(Extent::new(prep.source.crop.w, prep.source.crop.h)?);
            if (reg.content.w, reg.content.h) != expected.as_tuple() {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "sprite '{}' region content dimensions mismatch crop",
                        info.key
                    ),
                });
            }
            let group = &self.groups[prep.group_index];
            if reg.orientation.is_rotated()
                && (!group.allow_rotation || self.options.rotation == RotationPolicy::Disallowed)
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("sprite '{}' cannot use this rotated region", info.key),
                });
            }
            let canon = group.canonical_sprite;
            let slot = &mut region_to_sprite[info.region_index as usize];
            match *slot {
                None => *slot = Some(canon),
                Some(existing) if existing != canon => {
                    return Err(TexPackerError::InvalidDocument {
                        reason: format!(
                            "region {} aliases sprites with distinct prepared content groups",
                            info.region_index
                        ),
                    });
                }
                Some(_) => {}
            }
        }

        Ok(RenderPlan {
            prepared: self,
            atlas,
            region_to_sprite,
        })
    }

    fn render_indexed(
        &self,
        atlas: &Atlas,
        region_to_sprite: &[Option<usize>],
        page_index: u32,
        channel_index: usize,
    ) -> Result<RenderedPage> {
        let page = atlas.pages.get(page_index as usize).ok_or_else(|| {
            TexPackerError::InvalidDocument {
                reason: format!("page index {page_index} out of bounds"),
            }
        })?;
        let ch_spec =
            self.channels
                .get(channel_index)
                .ok_or_else(|| TexPackerError::InvalidChannel {
                    reason: format!("channel index {channel_index} out of bounds"),
                })?;

        let mip_levels = self.options.sampling.mip_levels.max(1);
        let mut mips = Vec::with_capacity(mip_levels as usize);

        let extrude = self.effective_spacing.extrude;
        let gutter_mode = self.options.sampling.gutter_mode;
        let normal_rotation = ch_spec.semantic.normal_rotation();
        let has_alpha_4ch = ch_spec.format.has_alpha();
        let is_color_srgb = ch_spec.semantic == ChannelSemantic::ColorSrgb;
        let is_secondary = channel_index > 0;
        let mask_secondary_enabled = is_secondary && self.options.sampling.mask_secondary_channels;
        let bleed_threshold = self.effective_bleed_threshold();

        // Premultiplication ONLY applies to primary sRGB color channels with alpha.
        let do_premul = self.options.sampling.alpha_mode == AlphaMode::Premultiplied
            && !is_secondary
            && is_color_srgb
            && has_alpha_4ch;

        let effective_bg = if do_premul {
            premultiply_color(ch_spec.default_fill, ch_spec.semantic.color_space())
        } else {
            ch_spec.default_fill
        };

        // Allocate base mip 0 canvas filled with channel's default background.
        let is_tangent_normal = normal_rotation.is_some();
        let mut base = PixelBuffer::new_channel_filled(
            page.size,
            ch_spec.format,
            ch_spec.semantic.color_space(),
            effective_bg,
            is_tangent_normal,
            self.options.max_buffer_bytes,
        )?;

        // Reusable 1x1 placeholder for `EmptySpritePolicy::TransparentPixel`:
        // primary channel gets genuine transparent `[0,0,0,0]`, secondary PBR channels keep
        // their semantic neutral `effective_bg` (e.g. flat normal `[128,128,255,255]`, ORM default).
        let empty_placeholder_fill = if is_secondary {
            effective_bg
        } else {
            [0, 0, 0, 0]
        };
        let transparent_1x1 = PixelBuffer::new_channel_filled(
            Extent::new(1, 1)?,
            ch_spec.format,
            ch_spec.semantic.color_space(),
            empty_placeholder_fill,
            is_secondary && is_tangent_normal,
            16,
        )?;

        // Single reusable scratch buffer across all sprites and mip levels on this page.
        let mut bleed_scratch = BleedScratch::new();

        // Prepare per-region physically-oriented base buffers (plus optional rotated primary
        // silhouette alpha mask) for mip chains. Keeping `per_region_mips` in physical atlas
        // orientation guarantees odd-width/odd-height Rotated90Cw sprites downsample on the exact
        // same 2x2 texel grid as the GPU mip pyramid without ever double-swizzling normals.
        let mut per_region_mips: Vec<(Region, PixelBuffer, Option<Vec<f32>>)> = Vec::new();

        for r_idx in page.region_range() {
            let region = atlas.regions[r_idx];
            let Some(canon_idx) = region_to_sprite[r_idx] else {
                continue;
            };
            let sprite = &self.sprites[canon_idx];

            // Detect per-sprite source primary alpha so RGBA primary views still mask secondary
            // channels even when the primary output channel is configured as Rgb8.
            let sprite_primary_has_alpha =
                sprite.channel_views[0].is_some_and(|v| v.format().has_alpha());
            let use_primary_mask = mask_secondary_enabled && sprite_primary_has_alpha;
            let do_primary_bleed = self.options.sampling.alpha_bleed
                && !use_primary_mask
                && is_color_srgb
                && has_alpha_4ch;
            let do_secondary_dilate = self.options.sampling.alpha_bleed && use_primary_mask;

            // Extract or synthesize cropped sprite surface for this channel.
            let crop = sprite.source.crop;
            let primary_mask: Option<Vec<f32>> = if use_primary_mask
                && !sprite.force_transparent_pixel
                && (do_secondary_dilate || mip_levels > 1)
                && let Some(p_view) = sprite.channel_views[0]
            {
                Some(extract_alpha_mask_f32(p_view, crop, bleed_threshold))
            } else {
                None
            };

            let sprite_buf_owned: Option<PixelBuffer> = if sprite.force_transparent_pixel {
                Some(transparent_1x1.clone())
            } else if let Some(view) = sprite.channel_views[channel_index] {
                if do_primary_bleed || do_secondary_dilate || do_premul || mip_levels > 1 {
                    let mut cropped = PixelBuffer::new_zeroed(
                        Extent::new(crop.w, crop.h)?,
                        ch_spec.format,
                        ch_spec.semantic.color_space(),
                        self.options.max_buffer_bytes,
                    )?;
                    blit(
                        view,
                        &mut cropped,
                        BlitParams {
                            src_rect: crop,
                            dst_x: 0,
                            dst_y: 0,
                            orientation: Orientation::Upright,
                            extrude: 0,
                            gutter_mode: GutterMode::Transparent,
                            // Preserve TangentNormal semantic during upright crop so Rg8->Rgb8/Rgba8
                            // reconstructs positive-hemisphere +Z before dilation or mip generation.
                            normal_rotation,
                        },
                    )?;
                    if do_primary_bleed {
                        alpha_bleed_rgba_with_scratch(
                            &mut cropped,
                            bleed_threshold,
                            &mut bleed_scratch,
                        );
                    } else if do_secondary_dilate && let Some(mask) = primary_mask.as_deref() {
                        dilate_masked_channel_ref(
                            &mut cropped,
                            ch_spec.semantic,
                            AlphaMaskRef::F32(mask),
                            bleed_threshold,
                            &mut bleed_scratch,
                        );
                    }
                    if do_premul {
                        premultiply_rgba(&mut cropped);
                    }
                    Some(cropped)
                } else {
                    None
                }
            } else {
                // Missing optional channel (e.g. sprite has no normal/ORM map): fill content with channel default!
                let filled = PixelBuffer::new_channel_filled(
                    Extent::new(crop.w, crop.h)?,
                    ch_spec.format,
                    ch_spec.semantic.color_space(),
                    effective_bg,
                    is_tangent_normal,
                    self.options.max_buffer_bytes,
                )?;
                Some(filled)
            };

            if let Some(buf) = sprite_buf_owned {
                if mip_levels > 1 && region.orientation == Orientation::Rotated90Cw {
                    // Rotate into physical atlas orientation ONCE (with normal swizzle applied once),
                    // then blit upright to mip 0 and downsample subsequent mips in physical grid order!
                    let phys_size = Extent::new(buf.height(), buf.width())?;
                    let mut phys_buf = PixelBuffer::new_zeroed(
                        phys_size,
                        ch_spec.format,
                        ch_spec.semantic.color_space(),
                        self.options.max_buffer_bytes,
                    )?;
                    blit(
                        buf.as_view(),
                        &mut phys_buf,
                        BlitParams {
                            src_rect: Rect::from_extent(0, 0, buf.size()),
                            dst_x: 0,
                            dst_y: 0,
                            orientation: Orientation::Rotated90Cw,
                            extrude: 0,
                            gutter_mode: GutterMode::Transparent,
                            normal_rotation,
                        },
                    )?;
                    let phys_mask =
                        primary_mask.map(|m| rotate_mask_90cw_f32(&m, buf.width(), buf.height()));
                    blit(
                        phys_buf.as_view(),
                        &mut base,
                        BlitParams {
                            src_rect: Rect::from_extent(0, 0, phys_buf.size()),
                            dst_x: region.content.x,
                            dst_y: region.content.y,
                            orientation: Orientation::Upright,
                            extrude,
                            gutter_mode,
                            normal_rotation: None,
                        },
                    )?;
                    per_region_mips.push((region, phys_buf, phys_mask));
                } else {
                    blit(
                        buf.as_view(),
                        &mut base,
                        BlitParams {
                            src_rect: Rect::from_extent(0, 0, buf.size()),
                            dst_x: region.content.x,
                            dst_y: region.content.y,
                            orientation: region.orientation,
                            extrude,
                            gutter_mode,
                            normal_rotation,
                        },
                    )?;
                    if mip_levels > 1 {
                        per_region_mips.push((region, buf, primary_mask));
                    }
                }
            } else if let Some(view) = sprite.channel_views[channel_index] {
                // Direct zero-copy blit straight from caller's borrowed `PixelView`!
                blit(
                    view,
                    &mut base,
                    BlitParams {
                        src_rect: crop,
                        dst_x: region.content.x,
                        dst_y: region.content.y,
                        orientation: region.orientation,
                        extrude,
                        gutter_mode,
                        normal_rotation,
                    },
                )?;
            }
        }

        mips.push(base);

        // Per-sprite mipmap generation prevents cross-sprite color bleeding in higher mip levels!
        if mip_levels > 1 {
            let mut cur_w = page.size.width();
            let mut cur_h = page.size.height();
            let mut current_sprites = per_region_mips;
            let clamp_to_grid = gutter_mode == GutterMode::ClampEdge;

            for level in 1..mip_levels {
                cur_w = (cur_w / 2).max(1);
                cur_h = (cur_h / 2).max(1);
                let mip_extent = Extent::new(cur_w, cur_h)?;
                let mut mip_canvas = PixelBuffer::new_channel_filled(
                    mip_extent,
                    ch_spec.format,
                    ch_spec.semantic.color_space(),
                    effective_bg,
                    is_tangent_normal,
                    self.options.max_buffer_bytes,
                )?;

                let shift = level;
                let mip_extrude = extrude >> shift;
                let mut next_sprites = Vec::with_capacity(current_sprites.len());

                for (region, prev_buf, prev_mask) in current_sprites {
                    let prev_w = prev_buf.width();
                    let prev_h = prev_buf.height();
                    let has_mask = prev_mask.is_some();
                    let mut down = downsample_sprite_mip_masked_ref(
                        prev_buf.as_view(),
                        ch_spec.semantic,
                        if do_premul {
                            AlphaMode::Premultiplied
                        } else {
                            AlphaMode::Straight
                        },
                        prev_mask.as_deref().map(AlphaMaskRef::F32),
                        self.options.max_buffer_bytes,
                        clamp_to_grid,
                    )?;
                    let next_mask = prev_mask.map(|m| {
                        let (dm, _, _) =
                            downsample_alpha_mask_f32(&m, prev_w, prev_h, clamp_to_grid);
                        dm
                    });
                    if self.options.sampling.alpha_bleed {
                        if has_mask {
                            if let Some(mask) = next_mask.as_deref() {
                                dilate_masked_channel_ref(
                                    &mut down,
                                    ch_spec.semantic,
                                    AlphaMaskRef::F32(mask),
                                    bleed_threshold,
                                    &mut bleed_scratch,
                                );
                            }
                        } else if !do_premul && is_color_srgb && has_alpha_4ch {
                            alpha_bleed_rgba_with_scratch(
                                &mut down,
                                bleed_threshold,
                                &mut bleed_scratch,
                            );
                        }
                    }
                    let dst_x = (region.content.x >> shift).min(cur_w.saturating_sub(1));
                    let dst_y = (region.content.y >> shift).min(cur_h.saturating_sub(1));
                    // `down` is already in physical atlas orientation!
                    let rw = down.width();
                    let rh = down.height();
                    if dst_x + rw <= cur_w && dst_y + rh <= cur_h {
                        let safe_ext = mip_extrude
                            .min(dst_x)
                            .min(dst_y)
                            .min(cur_w - (dst_x + rw))
                            .min(cur_h - (dst_y + rh));
                        blit(
                            down.as_view(),
                            &mut mip_canvas,
                            BlitParams {
                                src_rect: Rect::from_extent(0, 0, down.size()),
                                dst_x,
                                dst_y,
                                orientation: Orientation::Upright,
                                extrude: safe_ext,
                                gutter_mode,
                                normal_rotation: None,
                            },
                        )?;
                    }
                    next_sprites.push((region, down, next_mask));
                }

                mips.push(mip_canvas);
                current_sprites = next_sprites;
            }
        }

        Ok(RenderedPage {
            page_index,
            channel_index,
            channel_name: ch_spec.name.clone(),
            premultiplied_alpha: do_premul,
            mips,
        })
    }

    /// Renders all `(page, channel)` combinations. Parallelizes across `(page, channel)` pairs
    /// when compiled with `feature = "parallel"`.
    pub fn render_all(&self, atlas: &Atlas) -> Result<Vec<RenderedPage>> {
        let plan = self.bind(atlas)?;
        let mut tasks = Vec::with_capacity(atlas.pages.len() * self.channels.len());
        for page in &atlas.pages {
            for ch_idx in 0..self.channels.len() {
                tasks.push((page.index, ch_idx));
            }
        }

        #[cfg(feature = "parallel")]
        {
            use rayon::prelude::*;
            tasks
                .par_iter()
                .map(|&(p, c)| plan.render_page(p, c))
                .collect()
        }

        #[cfg(not(feature = "parallel"))]
        {
            tasks
                .into_iter()
                .map(|(p, c)| plan.render_page(p, c))
                .collect()
        }
    }
}

/// Cache-friendly row-major alpha trim scan: finds top/bottom rows first (early exit on opaque rows),
/// then scans only `y1..=y2` row-by-row for min/max opaque `x`.
pub fn compute_trim_rect_row_major(view: PixelView<'_>, threshold: u8) -> Option<Rect> {
    let w = view.width();
    let h = view.height();
    let fmt = view.format();
    if !fmt.has_alpha() {
        return Some(Rect::new(0, 0, w, h));
    }

    if matches!(fmt, PixelFormat::Rgba8 | PixelFormat::Bgra8) {
        let row_has_opaque = |y: u32| -> bool {
            let row = view.row(y);
            row.as_chunks::<4>().0.iter().any(|px| px[3] > threshold)
        };

        let y1 = (0..h).find(|&y| row_has_opaque(y))?;
        let y2 = (y1..h).rev().find(|&y| row_has_opaque(y))?;

        let mut x1 = w;
        let mut x2 = 0u32;
        for y in y1..=y2 {
            let row = view.row(y);
            for x in 0..x1 {
                if row[x as usize * 4 + 3] > threshold {
                    x1 = x;
                    break;
                }
            }
            for x in (x2..w).rev() {
                if row[x as usize * 4 + 3] > threshold {
                    x2 = x;
                    break;
                }
            }
            if x1 == 0 && x2 + 1 == w {
                break;
            }
        }
        return Some(Rect::new(x1, y1, x2 - x1 + 1, y2 - y1 + 1));
    }

    // High-precision 8-byte formats (`Rgba16` / `Rgba16F`) using unified native alpha predicate.
    let row_has_opaque =
        |y: u32| -> bool { (0..w).any(|x| view.alpha_exceeds_threshold(x, y, threshold)) };
    let y1 = (0..h).find(|&y| row_has_opaque(y))?;
    let y2 = (y1..h).rev().find(|&y| row_has_opaque(y))?;

    let mut x1 = w;
    let mut x2 = 0u32;
    for y in y1..=y2 {
        for x in 0..x1 {
            if view.alpha_exceeds_threshold(x, y, threshold) {
                x1 = x;
                break;
            }
        }
        for x in (x2..w).rev() {
            if view.alpha_exceeds_threshold(x, y, threshold) {
                x2 = x;
                break;
            }
        }
        if x1 == 0 && x2 + 1 == w {
            break;
        }
    }

    Some(Rect::new(x1, y1, x2 - x1 + 1, y2 - y1 + 1))
}

#[inline]
fn canonical_f32_bits(v: f32) -> u32 {
    if v.is_nan() {
        f32::NAN.to_bits()
    } else if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

/// Evaluates the canonical pixel sample that `view` produces in `ch_spec`'s target format,
/// ensuring dedup fingerprints and exact equality agree across precision conversions,
/// normal-map center conventions, `-0.0`/`NaN`, and omitted-channel defaults.
#[inline]
fn canonical_channel_pixel_f32(
    view: PixelView<'_>,
    x: u32,
    y: u32,
    ch_spec: &ChannelSpec,
) -> [f32; 4] {
    let mut px = view.pixel_rgba_f32(x, y);
    let src_fmt = view.format();
    let dst_fmt = ch_spec.format;
    if ch_spec.semantic.normal_rotation().is_some()
        && (src_fmt != dst_fmt || src_fmt == PixelFormat::Rg8)
    {
        let n = decode_normal_pixel_f32(px, src_fmt);
        px = encode_normal_pixel_f32(n, px[3], dst_fmt);
    }
    dst_fmt.quantize_rgba_f32(px)
}

#[inline]
fn canonical_default_fill_f32(ch_spec: &ChannelSpec) -> [f32; 4] {
    let raw = channel_fill_f32(
        ch_spec.default_fill,
        ch_spec.format,
        ch_spec.semantic.normal_rotation().is_some(),
    );
    ch_spec.format.quantize_rgba_f32(raw)
}

fn sprite_fingerprint(sprite: &PreparedSprite<'_>, channels: &[ChannelSpec]) -> ContentFingerprint {
    let crop = sprite.source.crop;
    let mut hasher = Xxh3::new();
    hasher.update(&crop.w.to_le_bytes());
    hasher.update(&crop.h.to_le_bytes());
    hasher.update(&[u8::from(sprite.force_transparent_pixel)]);
    // Include primary alpha presence so non-alpha primary inputs (which disable secondary alpha
    // masking) never alias opaque RGBA primary inputs (which enable primary silhouette masking).
    let primary_has_alpha = sprite.channel_views[0].is_some_and(|v| v.format().has_alpha());
    hasher.update(&[u8::from(primary_has_alpha)]);

    // Stream canonical pixels through a fixed 4 KiB stack buffer (zero heap allocation even on
    // ultra-wide borrowed views!) across every channel so `None` vs `Some(default_fill)` and
    // equivalent inputs deduplicate cleanly while preserving exact 16-bit / HDR precision.
    if !sprite.force_transparent_pixel {
        let mut chunk_buf = [0u8; 4096];
        // When primary input carries alpha that the target primary format discards (e.g. RGBA -> RGB8),
        // secondary PBR masking/mips still consume the original primary alpha silhouette, so hash it too!
        if let Some(pview) = sprite.channel_views[0]
            && pview.format().has_alpha()
            && !channels[0].format.has_alpha()
        {
            let mut pos = 0usize;
            for dy in 0..crop.h {
                let sy = crop.y + dy;
                for dx in 0..crop.w {
                    let a_bits = canonical_f32_bits(pview.pixel_alpha_f32(crop.x + dx, sy));
                    chunk_buf[pos..pos + 4].copy_from_slice(&a_bits.to_le_bytes());
                    pos += 4;
                    if pos == chunk_buf.len() {
                        hasher.update(&chunk_buf);
                        pos = 0;
                    }
                }
            }
            if pos > 0 {
                hasher.update(&chunk_buf[..pos]);
            }
        }
        for (ch_idx, view_opt) in sprite.channel_views.iter().enumerate() {
            let ch_spec = &channels[ch_idx];
            let high_prec = ch_spec.format.is_high_precision()
                || view_opt.is_some_and(|v| v.format().is_high_precision());
            if high_prec {
                match view_opt {
                    Some(view) => {
                        let mut pos = 0usize;
                        for dy in 0..crop.h {
                            let sy = crop.y + dy;
                            for dx in 0..crop.w {
                                let px =
                                    canonical_channel_pixel_f32(*view, crop.x + dx, sy, ch_spec);
                                for &v in &px {
                                    chunk_buf[pos..pos + 4]
                                        .copy_from_slice(&canonical_f32_bits(v).to_le_bytes());
                                    pos += 4;
                                }
                                if pos == chunk_buf.len() {
                                    hasher.update(&chunk_buf);
                                    pos = 0;
                                }
                            }
                        }
                        if pos > 0 {
                            hasher.update(&chunk_buf[..pos]);
                        }
                    }
                    None => {
                        let f = canonical_default_fill_f32(ch_spec);
                        let mut cell = [0u8; 16];
                        for (k, &v) in f.iter().enumerate() {
                            cell[k * 4..(k + 1) * 4]
                                .copy_from_slice(&canonical_f32_bits(v).to_le_bytes());
                        }
                        for c in chunk_buf.as_chunks_mut::<16>().0 {
                            *c = cell;
                        }
                        let mut rem_pixels = (crop.w as u64) * (crop.h as u64);
                        while rem_pixels > 0 {
                            let take = rem_pixels.min(256) as usize;
                            hasher.update(&chunk_buf[..take * 16]);
                            rem_pixels -= take as u64;
                        }
                    }
                }
                continue;
            }
            match view_opt {
                Some(view) if view.format() == PixelFormat::Rgba8 => {
                    let sx = crop.x as usize * 4;
                    let len = crop.w as usize * 4;
                    for dy in 0..crop.h {
                        let row = view.row(crop.y + dy);
                        hasher.update(&row[sx..sx + len]);
                    }
                }
                Some(view) => {
                    let expand_rg8_normal = ch_spec.semantic.normal_rotation().is_some()
                        && view.format() == PixelFormat::Rg8;
                    let mut pos = 0usize;
                    for dy in 0..crop.h {
                        let sy = crop.y + dy;
                        for dx in 0..crop.w {
                            let mut px = view.pixel_rgba(crop.x + dx, sy);
                            if expand_rg8_normal {
                                px[2] = reconstruct_normal_z_u8(px[0], px[1]);
                            }
                            chunk_buf[pos..pos + 4].copy_from_slice(&px);
                            pos += 4;
                            if pos == chunk_buf.len() {
                                hasher.update(&chunk_buf);
                                pos = 0;
                            }
                        }
                    }
                    if pos > 0 {
                        hasher.update(&chunk_buf[..pos]);
                    }
                }
                None => {
                    let fill = ch_spec.default_fill;
                    for c in chunk_buf.as_chunks_mut::<4>().0 {
                        *c = fill;
                    }
                    let mut rem_pixels = (crop.w as u64) * (crop.h as u64);
                    while rem_pixels > 0 {
                        let take = rem_pixels.min(1024) as usize;
                        hasher.update(&chunk_buf[..take * 4]);
                        rem_pixels -= take as u64;
                    }
                }
            }
        }
    }

    ContentFingerprint {
        w: crop.w,
        h: crop.h,
        page_group: sprite.page_group,
        hash: hasher.digest(),
    }
}

fn extract_alpha_mask_f32(view: PixelView<'_>, crop: Rect, bleed_threshold: u8) -> Vec<f32> {
    let mut mask = Vec::with_capacity(crop.w as usize * crop.h as usize);
    for dy in 0..crop.h {
        let sy = crop.y + dy;
        for dx in 0..crop.w {
            let sx = crop.x + dx;
            if view.alpha_exceeds_threshold(sx, sy, bleed_threshold) {
                let a = view.pixel_alpha_f32(sx, sy);
                mask.push(if a.is_finite() {
                    a.clamp(0.0, 1.0)
                } else {
                    0.0
                });
            } else {
                mask.push(0.0);
            }
        }
    }
    mask
}

/// Rotates a 1-float-per-pixel mask 90° clockwise using the exact same mapping as
/// `compositing::blit_rotated_90cw_tiled`: `dst(xx, yy) = src(yy, sh - 1 - xx)`.
fn rotate_mask_90cw_f32(mask: &[f32], sw: u32, sh: u32) -> Vec<f32> {
    let rw = sh as usize;
    let rh = sw as usize;
    let mut out = vec![0.0f32; rw * rh];
    for yy in 0..rh {
        let ix = yy;
        let drow = yy * rw;
        for xx in 0..rw {
            let iy = sh as usize - 1 - xx;
            out[drow + xx] = mask[iy * sw as usize + ix];
        }
    }
    out
}

fn place_group_in_free_rects(
    g: &ContentGroup,
    rotation: RotationPolicy,
    page_index: u32,
    alloc_extra: u32,
    align: u32,
    content_offset: u32,
    free_rects: &mut Vec<Rect>,
) -> Option<Region> {
    let can_rot = g.allow_rotation && rotation == RotationPolicy::Allowed;
    let mut best: Option<(u32, u32, Rect, Orientation)> = None;
    for &ori in if can_rot {
        &[Orientation::Upright, Orientation::Rotated90Cw][..]
    } else {
        &[Orientation::Upright][..]
    } {
        let oriented = ori.apply(g.content_size);
        let Some(aw) = oriented
            .width()
            .checked_add(alloc_extra)
            .and_then(|v| v.checked_next_multiple_of(align))
        else {
            continue;
        };
        let Some(ah) = oriented
            .height()
            .checked_add(alloc_extra)
            .and_then(|v| v.checked_next_multiple_of(align))
        else {
            continue;
        };
        for &fr in free_rects.iter() {
            if aw <= fr.w && ah <= fr.h {
                let rem_x = fr.w - aw;
                let rem_y = fr.h - ah;
                let short = rem_x.min(rem_y);
                let long = rem_x.max(rem_y);
                let cand = Rect::new(fr.x, fr.y, aw, ah);
                let is_better = match best {
                    None => true,
                    Some((bs, bl, br, _)) => (short, long, cand.y, cand.x) < (bs, bl, br.y, br.x),
                };
                if is_better {
                    best = Some((short, long, cand, ori));
                }
            }
        }
    }

    let (_, _, alloc, ori) = best?;
    let oriented = ori.apply(g.content_size);
    let content = Rect::from_extent(alloc.x + content_offset, alloc.y + content_offset, oriented);
    subtract_rect_from_free_list(free_rects, alloc);
    Some(Region {
        page_index,
        content,
        allocation: alloc,
        orientation: ori,
    })
}

fn validate_mip_levels_for_pages(atlas: &Atlas) -> Result<()> {
    let requested = atlas.meta.mip_levels;
    if requested == 0 || requested > 16 {
        return Err(TexPackerError::InvalidSampling {
            reason: format!("mip_levels must be in 1..=16, got {requested}"),
        });
    }
    for page in &atlas.pages {
        let max_mips = SamplingOptions::max_mip_levels_for(page.size);
        if requested > max_mips {
            return Err(TexPackerError::InvalidSampling {
                reason: format!(
                    "requested mip_levels={requested} exceeds maximum full mip chain ({max_mips}) for page {} ({}x{})",
                    page.index,
                    page.size.width(),
                    page.size.height()
                ),
            });
        }
    }
    Ok(())
}

fn sprites_equal_all_channels(
    a: &PreparedSprite<'_>,
    b: &PreparedSprite<'_>,
    channels: &[ChannelSpec],
) -> bool {
    let ca = a.source.crop;
    let cb = b.source.crop;
    let a_has_alpha = a.channel_views[0].is_some_and(|v| v.format().has_alpha());
    let b_has_alpha = b.channel_views[0].is_some_and(|v| v.format().has_alpha());
    if ca.w != cb.w
        || ca.h != cb.h
        || a.force_transparent_pixel != b.force_transparent_pixel
        || a.page_group != b.page_group
        || a_has_alpha != b_has_alpha
    {
        return false;
    }
    if a.force_transparent_pixel {
        return true;
    }
    // Preserve native primary alpha equality whenever primary input carries alpha used for
    // secondary PBR masking even if `channels[0].format` drops alpha (e.g. Rgb8).
    if let (Some(pa), Some(pb)) = (a.channel_views[0], b.channel_views[0])
        && pa.format().has_alpha()
        && !channels[0].format.has_alpha()
    {
        for dy in 0..ca.h {
            for dx in 0..ca.w {
                if canonical_f32_bits(pa.pixel_alpha_f32(ca.x + dx, ca.y + dy))
                    != canonical_f32_bits(pb.pixel_alpha_f32(cb.x + dx, cb.y + dy))
                {
                    return false;
                }
            }
        }
    }
    for (ch_idx, (va, vb)) in a
        .channel_views
        .iter()
        .zip(b.channel_views.iter())
        .enumerate()
    {
        let ch_spec = &channels[ch_idx];
        match (va, vb) {
            (None, None) => {}
            (Some(va), Some(vb)) => {
                if va.format() == vb.format() && !va.format().is_float() {
                    let bpp = va.format().bytes_per_pixel();
                    let sxa = ca.x as usize * bpp;
                    let sxb = cb.x as usize * bpp;
                    let len = ca.w as usize * bpp;
                    for dy in 0..ca.h {
                        if va.row(ca.y + dy)[sxa..sxa + len] != vb.row(cb.y + dy)[sxb..sxb + len] {
                            return false;
                        }
                    }
                } else if ch_spec.format.is_high_precision()
                    || va.format().is_high_precision()
                    || vb.format().is_high_precision()
                {
                    for dy in 0..ca.h {
                        for dx in 0..ca.w {
                            let pa =
                                canonical_channel_pixel_f32(*va, ca.x + dx, ca.y + dy, ch_spec);
                            let pb =
                                canonical_channel_pixel_f32(*vb, cb.x + dx, cb.y + dy, ch_spec);
                            if !rgba_f32_eq(pa, pb) {
                                return false;
                            }
                        }
                    }
                } else {
                    let is_normal = ch_spec.semantic.normal_rotation().is_some();
                    let expand_a = is_normal && va.format() == PixelFormat::Rg8;
                    let expand_b = is_normal && vb.format() == PixelFormat::Rg8;
                    for dy in 0..ca.h {
                        for dx in 0..ca.w {
                            let mut pa = va.pixel_rgba(ca.x + dx, ca.y + dy);
                            let mut pb = vb.pixel_rgba(cb.x + dx, cb.y + dy);
                            if expand_a {
                                pa[2] = reconstruct_normal_z_u8(pa[0], pa[1]);
                            }
                            if expand_b {
                                pb[2] = reconstruct_normal_z_u8(pb[0], pb[1]);
                            }
                            if pa != pb {
                                return false;
                            }
                        }
                    }
                }
            }
            (Some(v), None) => {
                if !view_matches_fill(*v, ca, ch_spec) {
                    return false;
                }
            }
            (None, Some(v)) => {
                if !view_matches_fill(*v, cb, ch_spec) {
                    return false;
                }
            }
        }
    }
    true
}

fn rgba_f32_eq(a: [f32; 4], b: [f32; 4]) -> bool {
    canonical_f32_bits(a[0]) == canonical_f32_bits(b[0])
        && canonical_f32_bits(a[1]) == canonical_f32_bits(b[1])
        && canonical_f32_bits(a[2]) == canonical_f32_bits(b[2])
        && canonical_f32_bits(a[3]) == canonical_f32_bits(b[3])
}

fn view_matches_fill(view: PixelView<'_>, crop: Rect, ch_spec: &ChannelSpec) -> bool {
    if ch_spec.format.is_high_precision() || view.format().is_high_precision() {
        let f = canonical_default_fill_f32(ch_spec);
        for dy in 0..crop.h {
            for dx in 0..crop.w {
                let px = canonical_channel_pixel_f32(view, crop.x + dx, crop.y + dy, ch_spec);
                if !rgba_f32_eq(px, f) {
                    return false;
                }
            }
        }
        return true;
    }
    let fill = ch_spec.default_fill;
    let expand_rg8_normal =
        ch_spec.semantic.normal_rotation().is_some() && view.format() == PixelFormat::Rg8;
    for dy in 0..crop.h {
        for dx in 0..crop.w {
            let mut px = view.pixel_rgba(crop.x + dx, crop.y + dy);
            if expand_rg8_normal {
                px[2] = reconstruct_normal_z_u8(px[0], px[1]);
            }
            if px != fill {
                return false;
            }
        }
    }
    true
}

fn subtract_rect_from_free_list(free_rects: &mut Vec<Rect>, used: Rect) {
    let mut i = 0;
    while i < free_rects.len() {
        let fr = free_rects[i];
        if !fr.intersects(&used) {
            i += 1;
            continue;
        }
        free_rects.swap_remove(i);
        if used.x > fr.x {
            free_rects.push(Rect::new(fr.x, fr.y, used.x - fr.x, fr.h));
        }
        if used.end_x() < fr.end_x() {
            let ux2 = used.end_x() as u32;
            free_rects.push(Rect::new(
                ux2,
                fr.y,
                (fr.end_x() - used.end_x()) as u32,
                fr.h,
            ));
        }
        if used.y > fr.y {
            free_rects.push(Rect::new(fr.x, fr.y, fr.w, used.y - fr.y));
        }
        if used.end_y() < fr.end_y() {
            let uy2 = used.end_y() as u32;
            free_rects.push(Rect::new(
                fr.x,
                uy2,
                fr.w,
                (fr.end_y() - used.end_y()) as u32,
            ));
        }
    }
    // Prune free rectangles strictly contained inside another free rectangle.
    let mut a = 0;
    while a < free_rects.len() {
        let mut removed = false;
        for b in 0..free_rects.len() {
            if a != b && free_rects[b].contains(&free_rects[a]) {
                free_rects.swap_remove(a);
                removed = true;
                break;
            }
        }
        if !removed {
            a += 1;
        }
    }
}
