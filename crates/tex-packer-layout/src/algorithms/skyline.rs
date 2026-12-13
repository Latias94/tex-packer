use alloc::vec;
use alloc::vec::Vec;

use super::{RawPlacement, WorkItem};
use crate::geometry::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkylineMode {
    BottomLeft,
    /// Wei et al. edge-match fitness + caving degree scoring.
    Fitness,
}

type SkylineBest = ((u64, u64, u32, u32), usize, Rect, bool);
type GlobalValleyBest = ((u8, u64, u32), usize, u32, u32, bool);
type WasteBest = ((u64, u32, u32, u32), usize, Rect, bool);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SkylineSeg {
    x: u32,
    y: u32,
    w: u32,
}

impl SkylineSeg {
    #[inline]
    const fn end_x(self) -> u32 {
        self.x + self.w
    }
}

/// Skyline packer with single-pass window evaluation, Wei et al. Fitness/Caving scoring,
/// and a mathematically repaired WasteMap (captures enclosed gaps BEFORE mutating the
/// skyline and properly splits leftover space when reusing a waste slot).
#[derive(Clone)]
pub(crate) struct SkylinePacker {
    gw: u32,
    gh: u32,
    segs: Vec<SkylineSeg>,
    mode: SkylineMode,
    waste: Option<WasteMap>,
    remaining_area: u64,
}

impl SkylinePacker {
    pub(crate) fn new(gw: u32, gh: u32, mode: SkylineMode, use_waste_map: bool) -> Self {
        Self {
            gw,
            gh,
            segs: vec![SkylineSeg { x: 0, y: 0, w: gw }],
            mode,
            waste: use_waste_map.then(WasteMap::new),
            remaining_area: gw as u64 * gh as u64,
        }
    }

    #[inline]
    pub(crate) fn remaining_area(&self) -> u64 {
        self.remaining_area
    }

    #[inline]
    pub(crate) fn is_full(&self) -> bool {
        self.remaining_area == 0
    }

    /// Evaluates placement at skyline segment `start` in a single scan, returning
    /// `(y, wasted_area, right_wall_height)` if `(w, h)` fits within page bounds.
    #[inline]
    fn eval_at(&self, start: usize, w: u32, h: u32) -> Option<(u32, u64, u32)> {
        let start_x = self.segs[start].x;
        if start_x as u64 + w as u64 > self.gw as u64 {
            return None;
        }
        let mut max_y = 0u32;
        let mut width_left = w;
        let mut i = start;
        let mut seg_area_sum = 0u64;
        while width_left > 0 {
            if i >= self.segs.len() {
                return None;
            }
            let seg = self.segs[i];
            if seg.y > max_y {
                max_y = seg.y;
                if max_y as u64 + h as u64 > self.gh as u64 {
                    return None;
                }
            }
            let use_w = width_left.min(seg.w);
            seg_area_sum += use_w as u64 * seg.y as u64;
            width_left -= use_w;
            i += 1;
        }
        if max_y as u64 + h as u64 > self.gh as u64 {
            return None;
        }
        let waste = (w as u64 * max_y as u64).saturating_sub(seg_area_sum);
        let end_x = start_x + w;
        let right_wall = if end_x == self.gw {
            self.gh
        } else {
            // Segment strictly containing or starting at `end_x`
            let last_idx = i - 1;
            if self.segs[last_idx].end_x() > end_x {
                self.segs[last_idx].y
            } else if i < self.segs.len() {
                self.segs[i].y
            } else {
                self.gh
            }
        };
        Some((max_y, waste, right_wall))
    }

    #[inline]
    fn left_wall_height(&self, idx: usize) -> u32 {
        if idx == 0 {
            self.gh
        } else {
            self.segs[idx - 1].y
        }
    }

    /// Computes `(primary, secondary, y_bottom, x)` tuple where lower is better.
    #[inline]
    fn score_candidate(
        &self,
        idx: usize,
        y: u32,
        w: u32,
        h: u32,
        waste: u64,
        right_wall: u32,
    ) -> (u64, u64, u32, u32) {
        let bottom = y + h;
        let x = self.segs[idx].x;
        match self.mode {
            SkylineMode::BottomLeft => (bottom as u64, self.segs[idx].w as u64, bottom, x),
            SkylineMode::Fitness => {
                let left_wall = self.left_wall_height(idx);
                let seg_w = self.segs[idx].w;
                let mut fitness: u64 = 0;
                // Exact gap width match
                if w == seg_w && waste == 0 {
                    fitness += 4;
                }
                // Flush with left or right neighbor height (caving / edge-match)
                if left_wall == bottom {
                    fitness += 3;
                } else if left_wall > y {
                    fitness += 1;
                }
                if right_wall == bottom {
                    fitness += 3;
                } else if right_wall > y {
                    fitness += 1;
                }
                // Strongly avoid enclosed waste, then prefer higher fitness, then lower y+h.
                let waste_bucket = if waste == 0 { 0 } else { waste + 16 };
                let inv_fitness = 16u64.saturating_sub(fitness);
                (waste_bucket, (bottom as u64) * 32 + inv_fitness, bottom, x)
            }
        }
    }

    pub(crate) fn try_place(&mut self, item: &WorkItem, work_idx: usize) -> Option<RawPlacement> {
        if item.grid_area() > self.remaining_area {
            return None;
        }

        // Try waste map first when enabled.
        if let Some(wm) = &mut self.waste
            && let Some((rect, rotated)) = wm.try_place(item.rw, item.rh, item.allow_rot)
        {
            self.remaining_area = self
                .remaining_area
                .saturating_sub(rect.w as u64 * rect.h as u64);
            return Some(RawPlacement {
                work_idx,
                gx: rect.x,
                gy: rect.y,
                gw: rect.w,
                gh: rect.h,
                rotated,
            });
        }

        let mut best: Option<SkylineBest> = None;

        for idx in 0..self.segs.len() {
            if let Some((y, waste, rw)) = self.eval_at(idx, item.rw, item.rh) {
                let key = self.score_candidate(idx, y, item.rw, item.rh, waste, rw);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((
                        key,
                        idx,
                        Rect::new(self.segs[idx].x, y, item.rw, item.rh),
                        false,
                    ));
                }
            }
            if item.allow_rot
                && item.rw != item.rh
                && let Some((y, waste, rw)) = self.eval_at(idx, item.rh, item.rw)
            {
                let key = self.score_candidate(idx, y, item.rh, item.rw, waste, rw);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((
                        key,
                        idx,
                        Rect::new(self.segs[idx].x, y, item.rh, item.rw),
                        true,
                    ));
                }
            }
        }

        let (_, idx, rect, rotated) = best?;

        // CRITICAL: Capture enclosed waste areas BEFORE mutating the skyline!
        let lost_waste = self.capture_waste_before_split(idx, &rect);
        self.apply_split_and_merge(idx, &rect);
        self.remaining_area = self
            .remaining_area
            .saturating_sub(rect.w as u64 * rect.h as u64)
            .saturating_sub(lost_waste);

        Some(RawPlacement {
            work_idx,
            gx: rect.x,
            gy: rect.y,
            gw: rect.w,
            gh: rect.h,
            rotated,
        })
    }

    /// Captures all vertical gaps underneath `rect` into `WasteMap` (if enabled)
    /// BEFORE the skyline segments are overwritten. Returns unrecoverable waste area
    /// when `WasteMap` is disabled so `remaining_area` stays tight.
    fn capture_waste_before_split(&mut self, start_idx: usize, rect: &Rect) -> u64 {
        let rect_left = rect.x;
        let rect_right = rect.x + rect.w;
        let mut unrecoverable = 0u64;
        let mut i = start_idx;
        while i < self.segs.len() && self.segs[i].x < rect_right {
            let seg = self.segs[i];
            let left = seg.x.max(rect_left);
            let right = seg.end_x().min(rect_right);
            if right > left && seg.y < rect.y {
                let w = right - left;
                let h = rect.y - seg.y;
                if let Some(wm) = &mut self.waste {
                    wm.add_gap(Rect::new(left, seg.y, w, h));
                } else {
                    unrecoverable += w as u64 * h as u64;
                }
            }
            i += 1;
        }
        unrecoverable
    }

    /// Updates the skyline contour in a single O(S) slice splice + local merge.
    fn apply_split_and_merge(&mut self, idx: usize, rect: &Rect) {
        let new_seg = SkylineSeg {
            x: rect.x,
            y: rect.y + rect.h,
            w: rect.w,
        };
        let new_right = new_seg.end_x();

        // Find range of existing segments completely or partially covered by [rect.x, new_right).
        let mut end = idx;
        let mut tail_seg: Option<SkylineSeg> = None;
        while end < self.segs.len() && self.segs[end].x < new_right {
            let seg = self.segs[end];
            if seg.end_x() > new_right {
                tail_seg = Some(SkylineSeg {
                    x: new_right,
                    y: seg.y,
                    w: seg.end_x() - new_right,
                });
                end += 1;
                break;
            }
            end += 1;
        }

        // Replace `idx..end` with `[new_seg]` or `[new_seg, tail_seg]`.
        if let Some(tail) = tail_seg {
            self.segs.splice(idx..end, [new_seg, tail]);
        } else {
            self.segs.splice(idx..end, [new_seg]);
        }

        // Local merge around `idx` (at most 2 merges possible!).
        let start_merge = idx.saturating_sub(1);
        let mut k = start_merge;
        while k + 1 < self.segs.len() && k <= idx + 2 {
            if self.segs[k].y == self.segs[k + 1].y && self.segs[k].end_x() == self.segs[k + 1].x {
                self.segs[k].w += self.segs[k + 1].w;
                self.segs.remove(k + 1);
            } else {
                k += 1;
            }
        }
    }
}

/// Wei et al. Global Skyline-Fitness packer: instead of placing items in a fixed input order,
/// always selects the lowest skyline valley and chooses the unplaced item with the highest
/// fitness (`0..=3`: exact width + taller wall match + shorter wall match). When no remaining
/// item fits the lowest valley, raises that valley to its lower neighbor height.
pub(crate) fn pack_global_skyline_fitness(
    items: &[WorkItem],
    candidates: &[usize],
    gw: u32,
    gh: u32,
) -> (Vec<RawPlacement>, Vec<usize>) {
    let mut segs = vec![SkylineSeg { x: 0, y: 0, w: gw }];
    let mut placed_flags = vec![false; candidates.len()];
    let mut placements = Vec::with_capacity(candidates.len().min(128));
    let mut remaining_count = candidates.len();

    while remaining_count > 0 && !segs.is_empty() {
        // Find lowest skyline segment (tie-break: leftmost x).
        let (low_idx, low_seg) = segs
            .iter()
            .copied()
            .enumerate()
            .min_by_key(|&(_, s)| (s.y, s.x))
            .expect("non-empty skyline");

        if low_seg.y >= gh {
            break;
        }

        let left_h = if low_idx == 0 {
            gh
        } else {
            segs[low_idx - 1].y
        };
        let right_h = if low_idx + 1 == segs.len() {
            gh
        } else {
            segs[low_idx + 1].y
        };
        let place_left = left_h >= right_h;
        let tall_wall = left_h.max(right_h);
        let short_wall = left_h.min(right_h);
        let avail_h = gh - low_seg.y;

        // Score every unplaced item against the lowest valley.
        let mut best: Option<GlobalValleyBest> = None;
        for (pos, &work_idx) in candidates.iter().enumerate() {
            if placed_flags[pos] {
                continue;
            }
            let item = &items[work_idx];
            for &(pw, ph, rot) in &[(item.rw, item.rh, false), (item.rh, item.rw, true)] {
                if rot && (!item.allow_rot || item.rw == item.rh) {
                    continue;
                }
                if pw > low_seg.w || ph > avail_h {
                    continue;
                }
                let top = low_seg.y + ph;
                let exact_w = pw == low_seg.w;
                let match_tall = top == tall_wall;
                let match_short = top == short_wall;
                let fitness: u8 = match (exact_w, match_tall, match_short) {
                    (true, true, _) => 5,
                    (true, false, true) => 4,
                    (true, false, false) => 3,
                    (false, true, _) => 2,
                    (false, false, true) => 1,
                    (false, false, false) => 0,
                };
                // Higher fitness first, then larger area, then smaller id for determinism.
                let key = (fitness, pw as u64 * ph as u64, u32::MAX - item.id);
                if best.is_none_or(|(bk, ..)| key > bk) {
                    best = Some((key, pos, pw, ph, rot));
                }
            }
        }

        if let Some((_, pos, pw, ph, rot)) = best {
            placed_flags[pos] = true;
            remaining_count -= 1;
            let work_idx = candidates[pos];
            let gx = if place_left {
                low_seg.x
            } else {
                low_seg.end_x() - pw
            };
            let gy = low_seg.y;
            placements.push(RawPlacement {
                work_idx,
                gx,
                gy,
                gw: pw,
                gh: ph,
                rotated: rot,
            });

            // Split `low_seg` into placed portion + optional uncovered remainder.
            let placed_seg = SkylineSeg {
                x: gx,
                y: gy + ph,
                w: pw,
            };
            if pw == low_seg.w {
                segs[low_idx] = placed_seg;
            } else if place_left {
                let rem = SkylineSeg {
                    x: gx + pw,
                    y: gy,
                    w: low_seg.w - pw,
                };
                segs.splice(low_idx..=low_idx, [placed_seg, rem]);
            } else {
                let rem = SkylineSeg {
                    x: low_seg.x,
                    y: gy,
                    w: low_seg.w - pw,
                };
                segs.splice(low_idx..=low_idx, [rem, placed_seg]);
            }
            merge_skyline_around(&mut segs, low_idx);
        } else {
            // No remaining item can fit inside `low_seg`: raise valley to lower neighbor wall.
            let target_y = if low_idx == 0 && segs.len() == 1 {
                break;
            } else if low_idx == 0 {
                segs[1].y
            } else if low_idx + 1 == segs.len() {
                segs[low_idx - 1].y
            } else {
                segs[low_idx - 1].y.min(segs[low_idx + 1].y)
            };
            if target_y <= low_seg.y || target_y >= gh {
                // Entire remaining contour is flat or maxed out and nothing fits.
                if segs.len() == 1 {
                    break;
                }
                segs[low_idx].y = gh;
            } else {
                segs[low_idx].y = target_y;
            }
            merge_skyline_around(&mut segs, low_idx);
            if segs.len() == 1 && segs[0].y >= gh {
                break;
            }
        }
    }

    let rejected = candidates
        .iter()
        .enumerate()
        .filter_map(|(pos, &idx)| (!placed_flags[pos]).then_some(idx))
        .collect();
    (placements, rejected)
}

fn merge_skyline_around(segs: &mut Vec<SkylineSeg>, center: usize) {
    let start = center.saturating_sub(1);
    let mut i = start;
    while i + 1 < segs.len() && i <= center + 2 {
        if segs[i].y == segs[i + 1].y && segs[i].end_x() == segs[i + 1].x {
            segs[i].w += segs[i + 1].w;
            segs.remove(i + 1);
        } else {
            i += 1;
        }
    }
}

/// Disjoint free-rectangle waste map backed by local guillotine splitting & local neighbor merge.
#[derive(Clone)]
struct WasteMap {
    free: Vec<Rect>,
}

impl WasteMap {
    fn new() -> Self {
        Self { free: Vec::new() }
    }

    fn add_gap(&mut self, gap: Rect) {
        if gap.is_empty() {
            return;
        }
        self.free.push(gap);
        self.merge_last();
    }

    fn try_place(&mut self, w: u32, h: u32, allow_rot: bool) -> Option<(Rect, bool)> {
        let mut best: Option<WasteBest> = None;
        for (idx, &fr) in self.free.iter().enumerate() {
            if fr.w >= w && fr.h >= h {
                let area_fit = fr.w as u64 * fr.h as u64 - w as u64 * h as u64;
                let short = (fr.w - w).min(fr.h - h);
                let key = (area_fit, short, fr.y, fr.x);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((key, idx, Rect::new(fr.x, fr.y, w, h), false));
                }
            }
            if allow_rot && w != h && fr.w >= h && fr.h >= w {
                let area_fit = fr.w as u64 * fr.h as u64 - w as u64 * h as u64;
                let short = (fr.w - h).min(fr.h - w);
                let key = (area_fit, short, fr.y, fr.x);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((key, idx, Rect::new(fr.x, fr.y, h, w), true));
                }
            }
        }
        let (_, idx, placed, rotated) = best?;
        let chosen = self.free.swap_remove(idx);

        // Properly split the chosen waste rectangle into at most 2 disjoint remainders
        // along the longer leftover axis (fixing v0.3's bug that discarded chosen's remainder!).
        let dw = chosen.w - placed.w;
        let dh = chosen.h - placed.h;
        if dw > 0 && dh > 0 {
            if dw >= dh {
                self.add_gap(Rect::new(chosen.x + placed.w, chosen.y, dw, chosen.h));
                self.add_gap(Rect::new(chosen.x, chosen.y + placed.h, placed.w, dh));
            } else {
                self.add_gap(Rect::new(chosen.x, chosen.y + placed.h, chosen.w, dh));
                self.add_gap(Rect::new(chosen.x + placed.w, chosen.y, dw, placed.h));
            }
        } else if dw > 0 {
            self.add_gap(Rect::new(chosen.x + placed.w, chosen.y, dw, chosen.h));
        } else if dh > 0 {
            self.add_gap(Rect::new(chosen.x, chosen.y + placed.h, chosen.w, dh));
        }

        Some((placed, rotated))
    }

    /// Local O(F) coalescing for the most recently appended gap (repeats only when a merge happens).
    fn merge_last(&mut self) {
        while let Some(mut cur) = self.free.pop() {
            let mut merged = false;
            for i in 0..self.free.len() {
                let other = self.free[i];
                if cur.y == other.y && cur.h == other.h {
                    if cur.x + cur.w == other.x {
                        cur = Rect::new(cur.x, cur.y, cur.w + other.w, cur.h);
                        self.free.swap_remove(i);
                        merged = true;
                        break;
                    }
                    if other.x + other.w == cur.x {
                        cur = Rect::new(other.x, cur.y, cur.w + other.w, cur.h);
                        self.free.swap_remove(i);
                        merged = true;
                        break;
                    }
                }
                if cur.x == other.x && cur.w == other.w {
                    if cur.y + cur.h == other.y {
                        cur = Rect::new(cur.x, cur.y, cur.w, cur.h + other.h);
                        self.free.swap_remove(i);
                        merged = true;
                        break;
                    }
                    if other.y + other.h == cur.y {
                        cur = Rect::new(cur.x, other.y, cur.w, cur.h + other.h);
                        self.free.swap_remove(i);
                        merged = true;
                        break;
                    }
                }
            }
            self.free.push(cur);
            if !merged {
                break;
            }
        }
    }
}
