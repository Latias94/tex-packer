//! Packed pages and their contiguous placement ranges. Sample [`Placement::content`]
//! and reserve the entire [`Placement::allocation`] to avoid overlap.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::Range;

use crate::error::{LayoutError, Result};
use crate::geometry::{Extent, Orientation, Rect};
use crate::options::{LayoutItem, LayoutOptions};

/// One physical placement produced by offline layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Placement {
    /// Matches `LayoutItem::id`.
    pub item_id: u32,
    /// Zero-based index into `LayoutPlan::pages()`.
    pub page_index: u32,
    /// Visible content rectangle inside the page.
    pub content: Rect,
    /// Reserved physical allocation rectangle (content + gap + extrusion + alignment).
    pub allocation: Rect,
    /// Orientation of the placed content.
    pub orientation: Orientation,
}

/// Compact summary of one output page in a [`LayoutPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutPage {
    /// Zero-based position in [`LayoutPlan::pages`].
    pub index: u32,
    /// Final pixel dimensions after applying the page shape.
    pub size: Extent,
    placements_range: Range<usize>,
}

impl LayoutPage {
    /// Returns the zero-based page number used by placements.
    #[inline]
    pub const fn index(&self) -> u32 {
        self.index
    }

    /// Returns the full page dimensions in pixels, including margins.
    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    /// Returns the half-open range into [`LayoutPlan::placements`] for this page.
    #[inline]
    pub fn placement_range(&self) -> Range<usize> {
        self.placements_range.clone()
    }
}

/// Summary area and occupancy statistics for a [`LayoutPlan`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutStats {
    /// Number of output pages.
    pub num_pages: usize,
    /// Number of placed items across all pages.
    pub num_items: usize,
    /// Total pixels in the final page textures.
    pub page_area: u128,
    /// Total visible content area in pixels, excluding spacing.
    pub content_area: u128,
    /// Total reserved pixels, including gaps, extrusion and alignment.
    pub allocation_area: u128,
    /// Fraction of page area covered by content, from zero to one.
    pub content_occupancy: f64,
    /// Fraction of page area covered by allocations, from zero to one.
    pub allocation_occupancy: f64,
}

/// Validated, flat-array result of offline 2D rectangle layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutPlan {
    pages: Vec<LayoutPage>,
    placements: Vec<Placement>,
}

impl LayoutPlan {
    pub(crate) fn from_validated_parts(pages: Vec<LayoutPage>, placements: Vec<Placement>) -> Self {
        Self { pages, placements }
    }

    pub(crate) fn new_page(index: u32, size: Extent, placements_range: Range<usize>) -> LayoutPage {
        LayoutPage {
            index,
            size,
            placements_range,
        }
    }

    /// Returns page descriptors in page-index order.
    #[inline]
    pub fn pages(&self) -> &[LayoutPage] {
        &self.pages
    }

    /// Returns all placements grouped by page. Match inputs by [`Placement::item_id`].
    #[inline]
    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    /// Returns the placements for a zero-based page index or an empty slice if out of range.
    #[inline]
    pub fn page_placements(&self, page_index: usize) -> &[Placement] {
        match self.pages.get(page_index) {
            Some(page) => &self.placements[page.placements_range.clone()],
            None => &[],
        }
    }

    /// Computes aggregate pixel counts and occupancy across all pages.
    pub fn stats(&self) -> LayoutStats {
        let mut page_area = 0u128;
        let mut content_area = 0u128;
        let mut allocation_area = 0u128;

        for page in &self.pages {
            page_area += page.size.area();
        }
        for placement in &self.placements {
            content_area += placement.content.area();
            allocation_area += placement.allocation.area();
        }

        let ratio = |num: u128, den: u128| {
            if den == 0 {
                0.0
            } else {
                num as f64 / den as f64
            }
        };

        LayoutStats {
            num_pages: self.pages.len(),
            num_items: self.placements.len(),
            page_area,
            content_area,
            allocation_area,
            content_occupancy: ratio(content_area, page_area),
            allocation_occupancy: ratio(allocation_area, page_area),
        }
    }

    /// Runs `O(N log N)` sweep-line verification of containment, spacing/alignment, page constraints,
    /// `max_pages`, rotation policy, and zero overlapping allocations across every page.
    pub fn validate(&self, options: &LayoutOptions) -> Result<()> {
        let spacing = options.spacing.validate()?;
        let max_valid = options.page.max_valid_size()?;
        if let Some(limit) = options.max_pages
            && self.pages.len() > limit as usize
        {
            return Err(LayoutError::PageLimitExceeded {
                max_pages: limit,
                placed: self.placements.len(),
                total: self.placements.len(),
            });
        }
        let align = spacing.align;
        let border = spacing.border;
        let origin_offset = spacing.origin_offset;
        let content_offset = spacing.content_offset;
        let alloc_extra = spacing.allocation_extra;

        let mut expected_cursor = 0usize;
        for (page_idx, page) in self.pages.iter().enumerate() {
            if page.index as usize != page_idx {
                return Err(LayoutError::InvariantViolation {
                    reason: "page index mismatch",
                });
            }
            if page.placements_range.start != expected_cursor
                || page.placements_range.end < page.placements_range.start
                || page.placements_range.end > self.placements.len()
            {
                return Err(LayoutError::InvariantViolation {
                    reason: "page placement range is not contiguous or out of bounds",
                });
            }
            expected_cursor = page.placements_range.end;

            if !options.page.is_valid_page_size(page.size)
                || (options.page.fixed && page.size != max_valid)
            {
                return Err(LayoutError::InvariantViolation {
                    reason: "page violates PageConstraint limit, shape, or fixed size",
                });
            }
            let page_bounds = Rect::from_extent(0, 0, page.size);
            let slice = self.page_placements(page_idx);
            for p in slice {
                if p.page_index as usize != page_idx {
                    return Err(LayoutError::InvariantViolation {
                        reason: "placement page_index mismatch",
                    });
                }
                if options.rotation == crate::options::RotationPolicy::Disallowed
                    && p.orientation == Orientation::Rotated90Cw
                {
                    return Err(LayoutError::InvariantViolation {
                        reason: "rotated placement violates RotationPolicy::Disallowed",
                    });
                }
                if !p.allocation.contains(&p.content) {
                    return Err(LayoutError::InvariantViolation {
                        reason: "content rect escapes allocation rect",
                    });
                }
                if !page_bounds.contains(&p.allocation) {
                    return Err(LayoutError::InvariantViolation {
                        reason: "allocation rect escapes page bounds",
                    });
                }
                if p.allocation.x < origin_offset
                    || p.allocation.y < origin_offset
                    || p.allocation.end_x() + border as u64 > page.size.width() as u64
                    || p.allocation.end_y() + border as u64 > page.size.height() as u64
                {
                    return Err(LayoutError::InvariantViolation {
                        reason: "allocation violates page border margin",
                    });
                }
                if p.content.x != p.allocation.x.saturating_add(content_offset)
                    || p.content.y != p.allocation.y.saturating_add(content_offset)
                {
                    return Err(LayoutError::InvariantViolation {
                        reason: "content offset violates spacing extrude/gap",
                    });
                }
                let expected_aw = p
                    .content
                    .w
                    .checked_add(alloc_extra)
                    .and_then(|v| v.checked_next_multiple_of(align))
                    .ok_or(LayoutError::InvalidSpacing {
                        reason: "allocation width overflow during validation",
                    })?;
                let expected_ah = p
                    .content
                    .h
                    .checked_add(alloc_extra)
                    .and_then(|v| v.checked_next_multiple_of(align))
                    .ok_or(LayoutError::InvalidSpacing {
                        reason: "allocation height overflow during validation",
                    })?;
                if p.allocation.w != expected_aw || p.allocation.h != expected_ah {
                    return Err(LayoutError::InvariantViolation {
                        reason: "allocation dimensions violate spacing/alignment",
                    });
                }
                if align > 1
                    && (!p.allocation.x.is_multiple_of(align)
                        || !p.allocation.y.is_multiple_of(align)
                        || !p.allocation.w.is_multiple_of(align)
                        || !p.allocation.h.is_multiple_of(align))
                {
                    return Err(LayoutError::InvariantViolation {
                        reason: "allocation violates spacing.align",
                    });
                }
            }
            if has_overlapping_allocations(slice) {
                return Err(LayoutError::InvariantViolation {
                    reason: "overlapping allocations on page",
                });
            }
        }
        if expected_cursor != self.placements.len() {
            return Err(LayoutError::InvariantViolation {
                reason: "pages do not cover all placements",
            });
        }
        Ok(())
    }

    /// Runs [`Self::validate`] plus item-level checks verifying every input item is placed
    /// exactly once and all items sharing a non-`None` `page_group` reside on the same page.
    pub fn validate_items(&self, items: &[LayoutItem], options: &LayoutOptions) -> Result<()> {
        self.validate(options)?;
        if self.placements.len() != items.len() {
            return Err(LayoutError::InvariantViolation {
                reason: "placement count does not match input item count",
            });
        }
        let mut item_group: BTreeMap<u32, Option<u32>> = BTreeMap::new();
        for item in items {
            item_group.insert(item.id, item.page_group);
        }
        let mut group_page: BTreeMap<u32, u32> = BTreeMap::new();
        for p in &self.placements {
            let Some(&grp_opt) = item_group.get(&p.item_id) else {
                return Err(LayoutError::InvariantViolation {
                    reason: "placement references unknown item id",
                });
            };
            if let Some(grp) = grp_opt {
                if let Some(&expected_page) = group_page.get(&grp) {
                    if expected_page != p.page_index {
                        return Err(LayoutError::InvariantViolation {
                            reason: "co-page group split across multiple pages",
                        });
                    }
                } else {
                    group_page.insert(grp, p.page_index);
                }
            }
        }
        Ok(())
    }
}

/// `O(N log N)` sweep-line overlap detector over half-open rectangles.
pub(crate) fn has_overlapping_allocations(placements: &[Placement]) -> bool {
    if placements.len() < 2 {
        return false;
    }
    let mut events = Vec::with_capacity(placements.len() * 2);
    for (idx, p) in placements.iter().enumerate() {
        events.push((p.allocation.x as u64, true, idx));
        events.push((p.allocation.end_x(), false, idx));
    }
    // End events (false) sort before start events (true) at equal x so touching edges never collide.
    events.sort_unstable_by_key(|&(x, starts, idx)| (x, starts, idx));

    let mut active_by_y: BTreeMap<u32, usize> = BTreeMap::new();
    for (_, starts, idx) in events {
        let rect = placements[idx].allocation;
        if !starts {
            active_by_y.remove(&rect.y);
            continue;
        }
        if let Some((_, &prev_idx)) = active_by_y.range(..=rect.y).next_back()
            && rect.intersects(&placements[prev_idx].allocation)
        {
            return true;
        }
        if let Some((_, &next_idx)) = active_by_y.range(rect.y..).next()
            && rect.intersects(&placements[next_idx].allocation)
        {
            return true;
        }
        let replaced = active_by_y.insert(rect.y, idx);
        debug_assert!(replaced.is_none());
    }
    false
}
