use alloc::vec;
use alloc::vec::Vec;

use super::{AllocToken, DynamicAlloc, DynamicStats, TicketSource};
use crate::error::{LayoutError, Result};
use crate::geometry::{Extent, Orientation, Rect};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FreeBand {
    y: u32,
    h: u32,
}

#[derive(Debug, Clone)]
struct Shelf {
    y: u32,
    h: u32,
    /// Disjoint sorted 1D horizontal free spans `(x, w)` within `[0, width)`.
    free_spans: Vec<(u32, u32)>,
    live_count: u32,
}

#[derive(Debug, Clone, Copy)]
struct AllocSlot {
    generation: u64,
    active: bool,
    shelf_id: u32,
    x: u32,
    w: u32,
    h: u32,
}

/// Height-bucketed dynamic shelf allocator with exact token ownership and empty-shelf reclamation.
///
/// Guarantees:
/// - Vertical strips (`free_bands ∪ active_shelves`) strictly partition `[0, height)`.
/// - Within every shelf, 1D spans strictly partition `[0, width)`.
/// - Every `AllocToken` points directly to its owning `shelf_id`, eliminating mixed-height
///   overlap bugs by construction.
/// - When a shelf's `live_count` drops to 0, its vertical strip is immediately returned to
///   `free_bands` and coalesced with adjacent vertical free bands.
#[derive(Debug, Clone)]
pub struct BucketedShelfAllocator {
    tickets: TicketSource,
    size: Extent,
    free_bands: Vec<FreeBand>,
    shelves: Vec<Option<Shelf>>,
    free_shelf_ids: Vec<u32>,
    slots: Vec<AllocSlot>,
    free_slots: Vec<u32>,
    allocated_area: u128,
    live_count: usize,
}

type ShelfHit = ((u32, u32, u32), usize, usize, u32, u32, bool);
type NewShelfChoice = ((u32, u32), usize, u32, u32, u32, bool);

impl BucketedShelfAllocator {
    /// Creates an empty page with one free band spanning its height.
    pub fn new(size: Extent) -> Self {
        Self {
            tickets: TicketSource::default(),
            size,
            free_bands: vec![FreeBand {
                y: 0,
                h: size.height(),
            }],
            shelves: Vec::new(),
            free_shelf_ids: Vec::new(),
            slots: Vec::new(),
            free_slots: Vec::new(),
            allocated_area: 0,
            live_count: 0,
        }
    }

    /// Returns the current page dimensions in pixels.
    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    /// Expands the shelf allocator in-place to `new_size` while keeping every existing
    /// [`AllocToken`] and allocated [`Rect`] strictly valid at its original coordinates.
    pub fn grow(&mut self, new_size: Extent) -> Result<()> {
        let old_w = self.size.width();
        let old_h = self.size.height();
        let new_w = new_size.width();
        let new_h = new_size.height();
        if new_w < old_w || new_h < old_h {
            return Err(LayoutError::InvalidGrow {
                old_width: old_w,
                old_height: old_h,
                new_width: new_w,
                new_height: new_h,
            });
        }
        if new_w == old_w && new_h == old_h {
            return Ok(());
        }
        if let Some(dw) = new_w.checked_sub(old_w)
            && dw > 0
        {
            for shelf in self.shelves.iter_mut().flatten() {
                insert_and_coalesce_span(&mut shelf.free_spans, old_w, dw);
            }
        }
        if let Some(dh) = new_h.checked_sub(old_h)
            && dh > 0
        {
            insert_and_coalesce_band(&mut self.free_bands, old_h, dh);
        }
        self.size = new_size;
        Ok(())
    }

    /// Releases all allocations and invalidates their tokens, retaining the page size.
    pub fn clear(&mut self) {
        self.free_bands.clear();
        self.free_bands.push(FreeBand {
            y: 0,
            h: self.size.height(),
        });
        self.shelves.clear();
        self.free_shelf_ids.clear();
        self.free_slots.clear();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            slot.active = false;
            self.free_slots.push(idx as u32);
        }
        self.allocated_area = 0;
        self.live_count = 0;
    }

    /// Fits the request into a shelf, optionally rotated, or returns `None` on failure.
    pub fn allocate(&mut self, req: Extent, allow_rotation: bool) -> Option<DynamicAlloc> {
        if self.free_slots.is_empty() && self.slots.len() >= u32::MAX as usize {
            return None;
        }
        let rw = req.width();
        let rh = req.height();
        let page_w = self.size.width();
        let page_h = self.size.height();

        let can_upright = rw <= page_w && rh <= page_h;
        let can_rot = allow_rotation && rw != rh && rh <= page_w && rw <= page_h;
        if !can_upright && !can_rot {
            return None;
        }

        // Phase 1: Try an existing shelf with tight vertical fit (shelf.h >= h and waste <= shelf.h / 2).
        let mut tight_hit: Option<ShelfHit> = None;
        let mut loose_hit: Option<ShelfHit> = None;

        for (shelf_id, shelf_opt) in self.shelves.iter().enumerate() {
            let Some(shelf) = shelf_opt else {
                continue;
            };
            for &(pw, ph, rot) in &[(rw, rh, false), (rh, rw, true)] {
                if (rot && !can_rot) || (!rot && !can_upright) {
                    continue;
                }
                if ph > shelf.h {
                    continue;
                }
                if let Some((span_idx, &(sx, sw))) = shelf
                    .free_spans
                    .iter()
                    .enumerate()
                    .find(|&(_, &(_, w))| w >= pw)
                {
                    let h_waste = shelf.h - ph;
                    let w_waste = sw - pw;
                    let key = (h_waste, w_waste, sx);
                    if h_waste <= shelf.h / 2 {
                        if tight_hit.is_none_or(|(bk, ..)| key < bk) {
                            tight_hit = Some((key, shelf_id, span_idx, pw, ph, rot));
                        }
                    } else if loose_hit.is_none_or(|(bk, ..)| key < bk) {
                        loose_hit = Some((key, shelf_id, span_idx, pw, ph, rot));
                    }
                }
            }
        }

        if let Some((_, shelf_id, span_idx, pw, ph, rot)) = tight_hit {
            let ticket = self.tickets.issue()?;
            return Some(self.commit_on_shelf(shelf_id, span_idx, pw, ph, rot, ticket));
        }

        // Phase 2: Try carving a new quantized shelf from `free_bands` (prefer shorter orientation height).
        let mut new_shelf_choice: Option<NewShelfChoice> = None;
        for &(pw, ph, rot) in &[(rw, rh, false), (rh, rw, true)] {
            if (rot && !can_rot) || (!rot && !can_upright) {
                continue;
            }
            let target_h = quantize_shelf_height(ph).min(page_h);
            for (band_idx, band) in self.free_bands.iter().enumerate() {
                if band.h >= ph {
                    // Use quantized height if it fits inside band, else exact band height or exact `ph`.
                    let shelf_h = if band.h >= target_h { target_h } else { ph };
                    let leftover_h = band.h - shelf_h;
                    let key = (shelf_h, leftover_h);
                    if new_shelf_choice.is_none_or(|(bk, ..)| key < bk) {
                        new_shelf_choice = Some((key, band_idx, shelf_h, pw, ph, rot));
                    }
                }
            }
        }

        if let Some((_, band_idx, shelf_h, pw, ph, rot)) = new_shelf_choice {
            let ticket = self.tickets.issue()?;
            let band = self.free_bands[band_idx];
            let shelf_y = band.y;
            if band.h == shelf_h {
                self.free_bands.remove(band_idx);
            } else {
                self.free_bands[band_idx].y += shelf_h;
                self.free_bands[band_idx].h -= shelf_h;
            }
            let shelf = Shelf {
                y: shelf_y,
                h: shelf_h,
                free_spans: vec![(0, page_w)],
                live_count: 0,
            };
            let shelf_id = if let Some(id) = self.free_shelf_ids.pop() {
                self.shelves[id as usize] = Some(shelf);
                id as usize
            } else {
                let id = self.shelves.len();
                self.shelves.push(Some(shelf));
                id
            };
            return Some(self.commit_on_shelf(shelf_id, 0, pw, ph, rot, ticket));
        }

        // Phase 3: Fall back to a looser existing shelf if no vertical band remained.
        if let Some((_, shelf_id, span_idx, pw, ph, rot)) = loose_hit {
            let ticket = self.tickets.issue()?;
            return Some(self.commit_on_shelf(shelf_id, span_idx, pw, ph, rot, ticket));
        }

        None
    }

    fn commit_on_shelf(
        &mut self,
        shelf_id: usize,
        span_idx: usize,
        pw: u32,
        ph: u32,
        rot: bool,
        ticket: u64,
    ) -> DynamicAlloc {
        let shelf = self.shelves[shelf_id].as_mut().expect("active shelf");
        let (sx, sw) = shelf.free_spans[span_idx];
        debug_assert!(sw >= pw);
        if sw == pw {
            shelf.free_spans.remove(span_idx);
        } else {
            shelf.free_spans[span_idx] = (sx + pw, sw - pw);
        }
        shelf.live_count += 1;
        let rect = Rect::new(sx, shelf.y, pw, ph);

        let token = self.register_slot(shelf_id as u32, sx, pw, ph, ticket);
        self.allocated_area += rect.area();
        self.live_count += 1;

        DynamicAlloc {
            token,
            rect,
            orientation: if rot {
                Orientation::Rotated90Cw
            } else {
                Orientation::Upright
            },
        }
    }

    fn register_slot(&mut self, shelf_id: u32, x: u32, w: u32, h: u32, ticket: u64) -> AllocToken {
        if let Some(slot_idx) = self.free_slots.pop() {
            let slot = &mut self.slots[slot_idx as usize];
            slot.active = true;
            slot.generation = ticket;
            slot.shelf_id = shelf_id;
            slot.x = x;
            slot.w = w;
            slot.h = h;
            AllocToken::pack(slot_idx, ticket)
        } else {
            let slot_idx = self.slots.len() as u32;
            self.slots.push(AllocSlot {
                generation: ticket,
                active: true,
                shelf_id,
                x,
                w,
                h,
            });
            AllocToken::pack(slot_idx, ticket)
        }
    }

    /// Releases a live allocation. Returns `false` for a stale or unrelated token.
    pub fn deallocate(&mut self, token: AllocToken) -> bool {
        let slot_idx = token.slot() as usize;
        let Some(slot) = self.slots.get_mut(slot_idx) else {
            return false;
        };
        if !slot.active || slot.generation != token.generation() {
            return false;
        }
        let (shelf_id, x, w, h) = (slot.shelf_id as usize, slot.x, slot.w, slot.h);
        slot.active = false;
        self.free_slots.push(slot_idx as u32);
        self.allocated_area -= w as u128 * h as u128;
        self.live_count -= 1;

        let shelf = self.shelves[shelf_id]
            .as_mut()
            .expect("live slot must reference active shelf");
        insert_and_coalesce_span(&mut shelf.free_spans, x, w);
        shelf.live_count -= 1;

        if shelf.live_count == 0 {
            let reclaimed = self.shelves[shelf_id].take().expect("just verified");
            self.free_shelf_ids.push(shelf_id as u32);
            insert_and_coalesce_band(&mut self.free_bands, reclaimed.y, reclaimed.h);
        }

        true
    }

    /// Counts free bands and shelf spans. Unused height above a shorter item in
    /// an occupied span is unavailable until that span is released.
    pub fn stats(&self) -> DynamicStats {
        let capacity_area = self.size.area();
        let mut free_area = 0u128;
        let mut free_blocks = self.free_bands.len();
        for band in &self.free_bands {
            free_area += self.size.width() as u128 * band.h as u128;
        }
        for shelf in self.shelves.iter().flatten() {
            free_blocks += shelf.free_spans.len();
            for &(_, sw) in &shelf.free_spans {
                free_area += sw as u128 * shelf.h as u128;
            }
        }
        DynamicStats {
            capacity_area,
            allocated_area: self.allocated_area,
            free_area,
            free_blocks,
            live_count: self.live_count,
        }
    }
}

/// Quantizes shelf heights into compact buckets to maximize shelf reuse across similar sprites.
/// Uses checked arithmetic so extreme heights near `u32::MAX` never wrap around to 0.
#[inline]
fn quantize_shelf_height(h: u32) -> u32 {
    let step = if h <= 8 {
        return 8;
    } else if h <= 32 {
        4
    } else if h <= 128 {
        8
    } else if h <= 512 {
        16
    } else {
        32
    };
    h.checked_next_multiple_of(step).unwrap_or(h)
}

fn insert_and_coalesce_span(spans: &mut Vec<(u32, u32)>, x: u32, w: u32) {
    let pos = spans.partition_point(|&(sx, _)| sx < x);
    spans.insert(pos, (x, w));

    // Merge with next span if contiguous.
    if pos + 1 < spans.len() && spans[pos].0 + spans[pos].1 == spans[pos + 1].0 {
        spans[pos].1 += spans[pos + 1].1;
        spans.remove(pos + 1);
    }
    // Merge with previous span if contiguous.
    if pos > 0 && spans[pos - 1].0 + spans[pos - 1].1 == spans[pos].0 {
        spans[pos - 1].1 += spans[pos].1;
        spans.remove(pos);
    }
}

fn insert_and_coalesce_band(bands: &mut Vec<FreeBand>, y: u32, h: u32) {
    let pos = bands.partition_point(|b| b.y < y);
    bands.insert(pos, FreeBand { y, h });

    if pos + 1 < bands.len() && bands[pos].y + bands[pos].h == bands[pos + 1].y {
        bands[pos].h += bands[pos + 1].h;
        bands.remove(pos + 1);
    }
    if pos > 0 && bands[pos - 1].y + bands[pos - 1].h == bands[pos].y {
        bands[pos - 1].h += bands[pos].h;
        bands.remove(pos);
    }
}
