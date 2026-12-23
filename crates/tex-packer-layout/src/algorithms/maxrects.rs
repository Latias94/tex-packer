use alloc::vec::Vec;

use super::{RawPlacement, WorkItem};
use crate::geometry::{Extent, Orientation, Rect};

/// Incremental best-short-side-fit MaxRects packing in page-local coordinates.
/// Include any desired padding in both the occupied rectangles and inserted sizes.
#[derive(Clone)]
pub struct MaxRectsFreeSpace(MaxRectsPacker);

impl MaxRectsFreeSpace {
    /// Seeds a page with fixed allocations. Returns `None` for empty, overlapping
    /// or out-of-bounds allocations. An empty slice starts a blank page.
    pub fn new(page: Extent, occupied: &[Rect]) -> Option<Self> {
        let mut packer =
            MaxRectsPacker::new(page.width(), page.height(), MaxRectsRule::BestShortSideFit);
        for rect in occupied {
            if !packer.free.iter().any(|free| free.contains(rect)) {
                return None;
            }
            packer.commit_rect(rect);
        }
        Some(Self(packer))
    }

    /// Reserves a rectangle, optionally rotated clockwise. Failure leaves the page unchanged.
    pub fn insert(&mut self, size: Extent, allow_rotation: bool) -> Option<(Rect, Orientation)> {
        let (_, rect, rotated) = self
            .0
            .find_size(size.width(), size.height(), allow_rotation)?;
        self.0.commit_rect(&rect);
        Some((
            rect,
            if rotated {
                Orientation::Rotated90Cw
            } else {
                Orientation::Upright
            },
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaxRectsRule {
    BestAreaFit,
    BestShortSideFit,
    BestLongSideFit,
    BottomLeft,
    ContactPoint,
}

/// True maximal-rectangles 2D bin packer.
///
/// Key upgrades over v0.3:
/// - Always splits intersecting free rectangles into all 4 full-span maximal rectangles.
/// - Proved incremental pruning: only tests `new ⊆ surviving` and `new ⊆ new` using
///   reusable scratch buffers (eliminates the redundant full `O(F²)` pass).
/// - Deterministic tie-breaking independent of `swap_remove` order (no premature perfect-fit
///   early-out for BottomLeft/ContactPoint).
/// - Only tracks `used` rectangles when `ContactPoint` is selected.
/// - Includes `pack_global_best` (Jylänki §5.1 Global Best Choice).
#[derive(Clone)]
pub(crate) struct MaxRectsPacker {
    gw: u32,
    gh: u32,
    free: Vec<Rect>,
    scratch: Vec<Rect>,
    used: Vec<Rect>,
    rule: MaxRectsRule,
    remaining_area: u64,
}

type BestPlacement = ((i128, i128, u32, u32, u8), Rect, bool);
type GlobalBest = ((i128, i128, u32, u32, u8, u32), usize, Rect, bool);

impl MaxRectsPacker {
    pub(crate) fn new(gw: u32, gh: u32, rule: MaxRectsRule) -> Self {
        let mut free = Vec::with_capacity(64);
        free.push(Rect::new(0, 0, gw, gh));
        Self {
            gw,
            gh,
            free,
            scratch: Vec::with_capacity(32),
            used: Vec::new(),
            rule,
            remaining_area: gw as u64 * gh as u64,
        }
    }

    #[inline]
    pub(crate) fn free_rects(&self) -> &[Rect] {
        &self.free
    }

    #[inline]
    pub(crate) fn remaining_area(&self) -> u64 {
        self.remaining_area
    }

    #[inline]
    pub(crate) fn is_full(&self) -> bool {
        self.free.is_empty() || self.remaining_area == 0
    }

    /// Deterministic placement score where smaller tuple is better.
    #[inline]
    fn score(&self, fr: &Rect, w: u32, h: u32) -> (i128, i128, u32, u32) {
        let dw = (fr.w - w) as i128;
        let dh = (fr.h - h) as i128;
        let short_fit = dw.min(dh);
        let long_fit = dw.max(dh);
        let area_fit = fr.w as i128 * fr.h as i128 - w as i128 * h as i128;
        let top = fr.y + h;
        match self.rule {
            MaxRectsRule::BestAreaFit => (area_fit, short_fit, top, fr.x),
            MaxRectsRule::BestShortSideFit => (short_fit, long_fit, top, fr.x),
            MaxRectsRule::BestLongSideFit => (long_fit, short_fit, top, fr.x),
            MaxRectsRule::BottomLeft => (top as i128, fr.x as i128, fr.y, fr.x),
            MaxRectsRule::ContactPoint => {
                let contact = self.contact_score(fr.x, fr.y, w, h);
                (-(contact as i128), area_fit, top, fr.x)
            }
        }
    }

    fn contact_score(&self, x: u32, y: u32, w: u32, h: u32) -> u64 {
        let rx = x + w;
        let by = y + h;
        let mut score = 0u64;
        if x == 0 || rx == self.gw {
            score += h as u64;
        }
        if y == 0 || by == self.gh {
            score += w as u64;
        }
        for u in &self.used {
            let ux2 = u.x + u.w;
            let uy2 = u.y + u.h;
            if x == ux2 || u.x == rx {
                let overlap = by.min(uy2).saturating_sub(y.max(u.y));
                score += overlap as u64;
            }
            if y == uy2 || u.y == by {
                let overlap = rx.min(ux2).saturating_sub(x.max(u.x));
                score += overlap as u64;
            }
        }
        score
    }

    pub(crate) fn find_best_for(&self, item: &WorkItem) -> Option<BestPlacement> {
        self.find_size(item.rw, item.rh, item.allow_rot)
    }

    fn find_size(&self, rw: u32, rh: u32, allow_rot: bool) -> Option<BestPlacement> {
        if u64::from(rw) * u64::from(rh) > self.remaining_area {
            return None;
        }
        let mut best: Option<BestPlacement> = None;
        for fr in &self.free {
            if fr.w >= rw && fr.h >= rh {
                let (s1, s2, top, x) = self.score(fr, rw, rh);
                let key = (s1, s2, top, x, 0u8);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((key, Rect::new(fr.x, fr.y, rw, rh), false));
                }
            }
            if allow_rot && rw != rh && fr.w >= rh && fr.h >= rw {
                let (s1, s2, top, x) = self.score(fr, rh, rw);
                let key = (s1, s2, top, x, 1u8);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((key, Rect::new(fr.x, fr.y, rh, rw), true));
                }
            }
        }
        best
    }

    pub(crate) fn try_place(&mut self, item: &WorkItem, work_idx: usize) -> Option<RawPlacement> {
        let (_, rect, rotated) = self.find_best_for(item)?;
        self.commit_rect(&rect);
        Some(RawPlacement {
            work_idx,
            gx: rect.x,
            gy: rect.y,
            gw: rect.w,
            gh: rect.h,
            rotated,
        })
    }

    /// Commits a placed rectangle and incrementally maintains the maximal free list.
    pub(crate) fn commit_rect(&mut self, placed: &Rect) {
        self.scratch.clear();
        let px2 = placed.x + placed.w;
        let py2 = placed.y + placed.h;

        let mut i = 0;
        while i < self.free.len() {
            let fr = self.free[i];
            if fr.intersects(placed) {
                self.free.swap_remove(i);
                let fx2 = fr.x + fr.w;
                let fy2 = fr.y + fr.h;
                // All 4 full-span maximal splits:
                if placed.x > fr.x {
                    self.scratch
                        .push(Rect::new(fr.x, fr.y, placed.x - fr.x, fr.h));
                }
                if px2 < fx2 {
                    self.scratch.push(Rect::new(px2, fr.y, fx2 - px2, fr.h));
                }
                if placed.y > fr.y {
                    self.scratch
                        .push(Rect::new(fr.x, fr.y, fr.w, placed.y - fr.y));
                }
                if py2 < fy2 {
                    self.scratch.push(Rect::new(fr.x, py2, fr.w, fy2 - py2));
                }
            } else {
                i += 1;
            }
        }

        // Step 1: Drop any new rect contained inside an existing surviving maximal rect.
        // Note: An existing survivor can NEVER be contained inside a newly split rect
        // (each new rect is a strict subset of a previously maximal rect).
        let surviving = &self.free;
        self.scratch
            .retain(|nr| !surviving.iter().any(|old| contains_fast(old, nr)));

        // Step 2: Remove dominated rects within `scratch` only.
        prune_within(&mut self.scratch);

        // Step 3: Append surviving new maximal rects.
        self.free.append(&mut self.scratch);

        if matches!(self.rule, MaxRectsRule::ContactPoint) {
            self.used.push(*placed);
        }
        self.remaining_area = self
            .remaining_area
            .saturating_sub(placed.w as u64 * placed.h as u64);
    }

    /// Drops free rectangles strictly smaller than the smallest remaining item dimension.
    pub(crate) fn prune_too_small(&mut self, min_side: u32, min_area: u64) {
        if min_side <= 1 && min_area <= 1 {
            return;
        }
        self.free.retain(|fr| {
            fr.w >= min_side && fr.h >= min_side && fr.w as u64 * fr.h as u64 >= min_area
        });
    }
}

/// Jylänki §5.1 Global-Best MaxRects: at each step, picks the globally best `(item, free_rect, rot)`
/// across ALL remaining unplaced items rather than committing to a static sort order.
pub(crate) fn pack_global_best_maxrects(
    items: &[WorkItem],
    candidates: &[usize],
    gw: u32,
    gh: u32,
    rule: MaxRectsRule,
) -> (Vec<RawPlacement>, Vec<usize>) {
    let mut packer = MaxRectsPacker::new(gw, gh, rule);
    let mut remaining: Vec<usize> = candidates.to_vec();
    let mut placements = Vec::with_capacity(remaining.len().min(128));
    let mut rejected = Vec::new();

    // Maintain min_side / min_area lazily to aggressively prune dead sliver holes.
    while !remaining.is_empty() && !packer.is_full() {
        let mut best: Option<GlobalBest> = None;
        let mut min_side = u32::MAX;
        let mut min_area = u64::MAX;

        let mut i = 0;
        while i < remaining.len() {
            let work_idx = remaining[i];
            let item = &items[work_idx];
            if let Some(((s1, s2, top, x, rot_flag), rect, rotated)) = packer.find_best_for(item) {
                min_side = min_side.min(item.min_side());
                min_area = min_area.min(item.grid_area());
                let key = (s1, s2, top, x, rot_flag, item.id);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((key, i, rect, rotated));
                }
                i += 1;
            } else {
                // Free space only shrinks monotonically: an item that cannot fit now will never fit on this page.
                rejected.push(remaining.swap_remove(i));
            }
        }

        let Some((_, rem_pos, rect, rotated)) = best else {
            break;
        };
        let work_idx = remaining.swap_remove(rem_pos);
        packer.commit_rect(&rect);
        packer.prune_too_small(min_side, min_area);
        placements.push(RawPlacement {
            work_idx,
            gx: rect.x,
            gy: rect.y,
            gw: rect.w,
            gh: rect.h,
            rotated,
        });
    }

    rejected.extend(remaining);
    (placements, rejected)
}

#[inline]
fn contains_fast(outer: &Rect, inner: &Rect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x + inner.w <= outer.x + outer.w
        && inner.y + inner.h <= outer.y + outer.h
}

fn prune_within(rects: &mut Vec<Rect>) {
    let mut i = 0;
    while i < rects.len() {
        let mut j = i + 1;
        let mut remove_i = false;
        while j < rects.len() {
            if contains_fast(&rects[j], &rects[i]) {
                remove_i = true;
                break;
            }
            if contains_fast(&rects[i], &rects[j]) {
                rects.swap_remove(j);
                continue;
            }
            j += 1;
        }
        if remove_i {
            rects.swap_remove(i);
        } else {
            i += 1;
        }
    }
}
