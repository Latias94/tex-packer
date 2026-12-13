use alloc::vec;
use alloc::vec::Vec;

use super::maxrects::{MaxRectsPacker, MaxRectsRule};
use super::skyline::{SkylineMode, SkylinePacker};
use super::{RawPlacement, WorkItem};
use crate::geometry::Rect;

type BeamAction = ((i128, u32, u32, u8), Rect, bool);

/// Filtered Beam Search (FBS) with Corner-Occupying Actions (COA) inspired by
/// Chen, Peng & Tang (2025).
///
/// At each decision step, expands top-`branch_limit` corner-occupying placements
/// per beam state, filters branches with a fast deterministic Skyline-Fitness
/// lookahead rollout on the remaining items, and keeps the top `beam_width` states.
/// Strictly deterministic for any fixed `(beam_width, branch_limit)`.
pub(crate) fn pack_filtered_beam_search(
    items: &[WorkItem],
    ordered: &[usize],
    gw: u32,
    gh: u32,
    beam_width: usize,
    branch_limit: usize,
) -> (Vec<RawPlacement>, Vec<usize>) {
    let beam_width = beam_width.max(1);
    let branch_limit = branch_limit.max(1);

    #[derive(Clone)]
    struct BeamState {
        packer: MaxRectsPacker,
        placements: Vec<RawPlacement>,
        placed_area: u128,
        rejected: Vec<usize>,
    }

    let page_area = gw as u128 * gh as u128;
    let mut beam = vec![BeamState {
        packer: MaxRectsPacker::new(gw, gh, MaxRectsRule::BestShortSideFit),
        placements: Vec::with_capacity(ordered.len().min(128)),
        placed_area: 0,
        rejected: Vec::new(),
    }];

    // Bound lookahead horizon to keep Thorough fast even on several hundred items.
    let lookahead_horizon = 48usize;

    for (step, &work_idx) in ordered.iter().enumerate() {
        let item = &items[work_idx];
        let mut next_candidates: Vec<((u128, u128, u128, u32), BeamState)> = Vec::new();
        let remaining_slice = &ordered[step + 1..ordered.len().min(step + 1 + lookahead_horizon)];

        for (state_ord, state) in beam.iter().enumerate() {
            // Collect up to `branch_limit` distinct top corner-occupying placements in this state.
            let mut actions: Vec<BeamAction> = Vec::new();
            for fr in state.packer.free_rects() {
                if fr.w >= item.rw && fr.h >= item.rh {
                    let caving = corner_action_score(fr, item.rw, item.rh, gw, gh);
                    actions.push((
                        (caving, fr.y + item.rh, fr.x, 0),
                        Rect::new(fr.x, fr.y, item.rw, item.rh),
                        false,
                    ));
                }
                if item.allow_rot && item.rw != item.rh && fr.w >= item.rh && fr.h >= item.rw {
                    let caving = corner_action_score(fr, item.rh, item.rw, gw, gh);
                    actions.push((
                        (caving, fr.y + item.rw, fr.x, 1),
                        Rect::new(fr.x, fr.y, item.rh, item.rw),
                        true,
                    ));
                }
            }

            if actions.is_empty() {
                let mut skipped = state.clone();
                skipped.rejected.push(work_idx);
                let rem_cap = page_area.saturating_sub(skipped.placed_area);
                let rollout =
                    rollout_estimate(&skipped.packer, items, remaining_slice, gw, gh, rem_cap);
                let score = (
                    skipped.placed_area.saturating_add(rollout.placed_area),
                    skipped.placed_area,
                    u128::MAX - rollout.bbox_area,
                    u32::MAX - state_ord as u32,
                );
                next_candidates.push((score, skipped));
                continue;
            }

            actions.sort_unstable_by_key(|&(k, ..)| k);
            // Deduplicate identical placement rectangles (overlapping maximal rects often propose the same corner).
            let mut chosen = 0usize;
            let mut seen_rects: Vec<Rect> = Vec::with_capacity(branch_limit);
            for (_, rect, rotated) in actions {
                if seen_rects.contains(&rect) {
                    continue;
                }
                seen_rects.push(rect);
                let mut child = state.clone();
                child.packer.commit_rect(&rect);
                child.placements.push(RawPlacement {
                    work_idx,
                    gx: rect.x,
                    gy: rect.y,
                    gw: rect.w,
                    gh: rect.h,
                    rotated,
                });
                child.placed_area += rect.w as u128 * rect.h as u128;

                let rem_cap = page_area.saturating_sub(child.placed_area);
                let rollout =
                    rollout_estimate(&child.packer, items, remaining_slice, gw, gh, rem_cap);
                let total_placed = child.placed_area.saturating_add(rollout.placed_area);
                let score = (
                    total_placed,
                    child.placed_area,
                    u128::MAX - rollout.bbox_area,
                    u32::MAX - (state_ord as u32 * 16 + chosen as u32),
                );
                next_candidates.push((score, child));
                chosen += 1;
                if chosen >= branch_limit {
                    break;
                }
            }
        }

        // Select top `beam_width` states deterministically.
        next_candidates.sort_unstable_by_key(|a| core::cmp::Reverse(a.0));
        beam = next_candidates
            .into_iter()
            .take(beam_width)
            .map(|(_, s)| s)
            .collect();
    }

    // Choose the final state maximizing placed count/area, then minimizing tight bounding box area.
    let best = beam
        .into_iter()
        .max_by_key(|s| {
            let (mut mx, mut my) = (0u32, 0u32);
            for p in &s.placements {
                mx = mx.max(p.end_gx());
                my = my.max(p.end_gy());
            }
            let bbox = mx as u128 * my as u128;
            (s.placements.len(), s.placed_area, u128::MAX - bbox)
        })
        .expect("beam is non-empty");

    (best.placements, best.rejected)
}

/// Corner-occupying / caving score (lower is better): rewards tight wall contact,
/// exact edge matches, and compact bounding-box expansion.
#[inline]
fn corner_action_score(fr: &Rect, w: u32, h: u32, gw: u32, gh: u32) -> i128 {
    let dw = (fr.w - w) as i128;
    let dh = (fr.h - h) as i128;
    let short_fit = dw.min(dh);
    let long_fit = dw.max(dh);
    let mut bonus: i128 = 0;
    if dw == 0 {
        bonus += 64;
    }
    if dh == 0 {
        bonus += 64;
    }
    if fr.x == 0 || fr.x + w == gw {
        bonus += 16;
    }
    if fr.y == 0 || fr.y + h == gh {
        bonus += 16;
    }
    short_fit * 16 + long_fit - bonus
}

struct RolloutScore {
    placed_area: u128,
    bbox_area: u128,
}

/// Fast deterministic lookahead evaluation using a cloned MaxRects greedy pass
/// (or capacity-bounded Skyline-Fitness fallback when the free-rect list is large).
fn rollout_estimate(
    packer: &MaxRectsPacker,
    items: &[WorkItem],
    remaining: &[usize],
    gw: u32,
    gh: u32,
    remaining_capacity: u128,
) -> RolloutScore {
    if remaining.is_empty() || packer.is_full() || remaining_capacity == 0 {
        return RolloutScore {
            placed_area: 0,
            bbox_area: 0,
        };
    }

    // If free list is compact, run direct MaxRects lookahead; otherwise use capacity-bounded Skyline estimate.
    if packer.free_rects().len() <= 96 {
        let mut sim = packer.clone();
        let mut placed_area = 0u128;
        let mut mx = 0u32;
        let mut my = 0u32;
        for &idx in remaining {
            if let Some(p) = sim.try_place(&items[idx], idx) {
                placed_area += p.gw as u128 * p.gh as u128;
                mx = mx.max(p.end_gx());
                my = my.max(p.end_gy());
            }
        }
        RolloutScore {
            placed_area: placed_area.min(remaining_capacity),
            bbox_area: mx as u128 * my as u128,
        }
    } else {
        let mut sky = SkylinePacker::new(gw, gh, SkylineMode::Fitness, false);
        let mut placed_area = 0u128;
        let mut mx = 0u32;
        let mut my = 0u32;
        for &idx in remaining {
            let item_area = items[idx].grid_area() as u128;
            if placed_area + item_area > remaining_capacity {
                continue;
            }
            if let Some(p) = sky.try_place(&items[idx], idx) {
                placed_area += p.gw as u128 * p.gh as u128;
                mx = mx.max(p.end_gx());
                my = my.max(p.end_gy());
            }
        }
        RolloutScore {
            placed_area: placed_area.min(remaining_capacity),
            bbox_area: mx as u128 * my as u128,
        }
    }
}
